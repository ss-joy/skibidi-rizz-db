//! SQL text: quoting, paging queries, and splitting scripts into statements.

use super::{ColumnMeta, Engine, Kind, PageRequest, Table, TableKind, complete, rows::is_abbreviated, schema::Column};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, ops::Range};

pub fn ident(engine: Engine, name: &str) -> String {
    match engine {
        Engine::Mysql => format!("`{}`", name.replace('`', "``")),
        _ => format!("\"{}\"", name.replace('"', "\"\"")),
    }
}

/// Databases that belong to the server and are not offered for deletion.
/// `postgres` is the one tools connect to by default.
pub fn is_system_database(engine: Engine, name: &str) -> bool {
    match engine {
        Engine::Mysql => matches!(
            name.to_ascii_lowercase().as_str(),
            "mysql" | "sys" | "information_schema" | "performance_schema"
        ),
        _ => matches!(name, "postgres" | "template0" | "template1"),
    }
}

/// Databases the server keeps for itself. `postgres` is an ordinary one that
/// happens to always exist.
pub fn is_internal_database(engine: Engine, name: &str) -> bool {
    is_system_database(engine, name) && !(engine == Engine::Postgres && name == "postgres")
}

/// Schemas that come with the server. In MySQL a schema is a database.
pub fn is_internal_schema(engine: Engine, name: &str) -> bool {
    match engine {
        Engine::Postgres => matches!(name, "pg_catalog" | "information_schema"),
        Engine::Mysql => is_system_database(engine, name),
        Engine::Sqlite => false,
    }
}

pub fn check_database_name(engine: Engine, name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("Enter a name".into());
    }
    if name.contains('\0') {
        return Err("The name contains an invalid character".into());
    }
    // PostgreSQL would silently cut longer names off.
    if engine == Engine::Postgres && name.len() > 63 {
        return Err("PostgreSQL names can be at most 63 bytes long".into());
    }
    Ok(())
}

pub fn create_database(engine: Engine, name: &str) -> String {
    format!("CREATE DATABASE {}", ident(engine, name))
}

/// `disconnect` ends other sessions first, which needs PostgreSQL 13.
pub fn drop_database(engine: Engine, name: &str, disconnect: bool) -> String {
    let force = if disconnect && engine == Engine::Postgres { " WITH (FORCE)" } else { "" };
    format!("DROP DATABASE {}{force}", ident(engine, name))
}

/// Deletes tables and views. `kinds` holds what each of them is to the server,
/// such as `MATERIALIZED VIEW`. With `force`, PostgreSQL also deletes what
/// depends on them; the others leave foreign keys behind that lead nowhere.
pub fn drop_tables(engine: Engine, tables: &[(&Table, &str)], force: bool) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    match (engine, force) {
        // Waiting for a lock would otherwise never end.
        (Engine::Postgres, _) => {
            out.extend(["BEGIN".into(), "SET LOCAL lock_timeout = '10s'".into()]);
        }
        (Engine::Sqlite, _) => {
            // Has no effect inside of a transaction.
            out.push(format!("PRAGMA foreign_keys = {}", if force { "OFF" } else { "ON" }));
            // Checked at the end, so that the order of the tables is irrelevant.
            out.extend(["BEGIN IMMEDIATE".into(), "PRAGMA defer_foreign_keys = ON".into()]);
        }
        (Engine::Mysql, _) => {
            out.push("SET SESSION lock_wait_timeout = 10".into());
            out.push(format!("SET SESSION foreign_key_checks = {}", u8::from(!force)));
        }
    }
    let mut kinds = ["VIEW", "MATERIALIZED VIEW", "TABLE", "FOREIGN TABLE"];
    if engine == Engine::Mysql {
        // No transactions here. Tables are the ones that can fail.
        kinds.reverse();
    }
    for kind in kinds {
        let names = tables.iter().filter(|(_, k)| *k == kind);
        let names: Vec<_> = names.map(|(table, _)| table_name(engine, table)).collect();
        if names.is_empty() {
            continue;
        }
        match engine {
            Engine::Sqlite => out.extend(names.iter().map(|name| format!("DROP {kind} {name}"))),
            // A statement before may have deleted some of them already.
            Engine::Postgres if force => {
                out.push(format!("DROP {kind} IF EXISTS {} CASCADE", names.join(", ")));
            }
            _ => out.push(format!("DROP {kind} {}", names.join(", "))),
        }
    }
    if engine != Engine::Mysql {
        out.push("COMMIT".into());
    }
    out
}

pub fn literal(engine: Engine, value: &str) -> String {
    let value = value.replace('\'', "''");
    match engine {
        Engine::Mysql => format!("'{}'", value.replace('\\', "\\\\")),
        // PostgreSQL text cannot contain NUL at all.
        _ => format!("'{}'", value.replace('\0', "")),
    }
}

pub fn table_name(engine: Engine, table: &Table) -> String {
    match &table.schema {
        Some(schema) => format!("{}.{}", ident(engine, schema), ident(engine, &table.name)),
        None => ident(engine, &table.name),
    }
}

/// A name for the editor, quoted only when necessary.
pub fn readable(engine: Engine, name: &str) -> String {
    // Only PostgreSQL turns names without quotes into lower case.
    let simple = name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !(engine == Engine::Postgres && name.contains(|c: char| c.is_ascii_uppercase()))
        && !needs_quotes(&name.to_ascii_lowercase());
    if simple { name.to_string() } else { ident(engine, name) }
}

/// Like [`table_name`], but quoted only when necessary.
pub fn readable_name(engine: Engine, table: &Table) -> String {
    let part = |name: &str| readable(engine, name);
    match &table.schema {
        Some(schema) if !(engine == Engine::Postgres && schema == "public") => {
            format!("{}.{}", part(schema), part(&table.name))
        }
        _ => part(&table.name),
    }
}

/// Words that need quoting when used as a table or column name.
pub fn is_reserved(word: &str) -> bool {
    const RESERVED: &[&str] = &[
        "all", "and", "any", "as", "asc", "between", "by", "case", "check", "column", "constraint",
        "create", "cross", "current_date", "current_time", "current_timestamp", "current_user",
        "default", "delete", "desc", "distinct", "do", "drop", "else", "end", "except", "exists",
        "false", "fetch", "for", "foreign", "from", "full", "grant", "group", "groups", "having",
        "in", "index", "inner", "insert", "intersect", "into", "is", "join", "key", "keys", "left",
        "like", "limit", "natural", "not", "null", "offset", "on", "only", "or", "order", "outer",
        "primary", "rank", "references", "right", "row", "rows", "select", "session_user", "set",
        "some", "system", "table", "then", "to", "trigger", "true", "union", "unique", "update",
        "user", "using", "values", "when", "where", "window", "with",
    ];
    RESERVED.binary_search(&word).is_ok()
}

/// Words that at least one of the engines does not take as a plain name. Not
/// all of them are keywords in [`is_reserved`], because others allow them.
fn needs_quotes(word: &str) -> bool {
    const MORE: &[&str] = &[
        "accessible", "add", "alter", "analyse", "analyze", "array", "asensitive", "asymmetric",
        "authorization", "autoincrement", "before", "bigint", "binary", "blob", "both", "call",
        "cascade", "cast", "change", "char", "character", "collate", "collation", "commit",
        "concurrently", "condition", "continue", "convert", "cube", "cume_dist",
        "current_catalog", "current_role", "current_schema", "cursor", "database", "databases",
        "day_hour", "day_microsecond", "day_minute", "day_second", "dec", "decimal", "declare",
        "deferrable", "delayed", "dense_rank", "describe", "deterministic", "distinctrow",
        "div", "double", "dual", "each", "elseif", "empty", "enclosed", "escape", "escaped",
        "exit", "explain", "first_value", "float", "float4", "float8", "force", "freeze",
        "fulltext", "function", "generated", "get", "grouping", "high_priority",
        "hour_microsecond", "hour_minute", "hour_second", "if", "ignore", "ilike", "indexed",
        "infile", "initially", "inout", "insensitive", "int", "int1", "int2", "int3", "int4",
        "int8", "integer", "interval", "io_after_gtids", "io_before_gtids", "isnull", "iterate",
        "json_table", "kill", "lag", "last_value", "lateral", "lead", "leading", "leave",
        "linear", "lines", "load", "localtime", "localtimestamp", "lock", "long", "longblob",
        "longtext", "loop", "low_priority", "master_bind", "master_ssl_verify_server_cert",
        "match", "maxvalue", "mediumblob", "mediumint", "mediumtext", "middleint",
        "minute_microsecond", "minute_second", "mod", "modifies", "no_write_to_binlog",
        "nothing", "notnull", "nth_value", "ntile", "numeric", "of", "optimize",
        "optimizer_costs", "option", "optionally", "out", "outfile", "over", "overlaps",
        "partition", "percent_rank", "placing", "precision", "procedure", "purge", "raise",
        "range", "read", "read_write", "reads", "real", "recursive", "regexp", "release",
        "rename", "repeat", "replace", "require", "resignal", "restrict", "return", "returning",
        "revoke", "rlike", "row_number", "schema", "schemas", "second_microsecond", "sensitive",
        "separator", "show", "signal", "similar", "smallint", "spatial", "specific", "sql",
        "sql_big_result", "sql_calc_found_rows", "sql_small_result", "sqlexception", "sqlstate",
        "sqlwarning", "ssl", "starting", "stored", "straight_join", "symmetric", "system_user",
        "tablesample", "terminated", "tinyblob", "tinyint", "tinytext", "trailing",
        "transaction", "undo", "unlock", "unsigned", "usage", "use", "utc_date", "utc_time",
        "utc_timestamp", "varbinary", "varchar", "varcharacter", "variadic", "varying",
        "verbose", "virtual", "while", "write", "xor", "year_month", "zerofill",
    ];
    is_reserved(word) || MORE.binary_search(&word).is_ok()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Sort {
    pub column: String,
    pub descending: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Op {
    Equals,
    NotEquals,
    IsNull,
    IsNotNull,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Filter {
    Column { column: String, op: Op, value: String },
    /// Rows with this text in any column.
    Search(String),
    /// A raw `WHERE` expression.
    Sql(String),
}

impl Filter {
    /// What was typed into the filter box: a condition, or else text to look
    /// for. Text in quotes is always looked for.
    pub fn parse(engine: Engine, table: &Table, text: &str) -> Option<Self> {
        const OPERATORS: [&str; 10] = [
            "LIKE", "ILIKE", "IS", "IN", "BETWEEN", "SIMILAR", "REGEXP", "RLIKE", "GLOB", "MATCH",
        ];
        let mut text = text.trim().trim_end_matches(|c: char| c == ';' || c.is_whitespace());
        if let Some((first, rest)) = text.split_once(char::is_whitespace)
            && first.eq_ignore_ascii_case("where")
        {
            text = rest.trim_start();
        }
        if text.is_empty() {
            return None;
        }
        let tokens: Vec<_> = Lexer { text, pos: 0, engine }.collect();
        if let [(Token::Other, _)] = tokens[..]
            && text.len() > 2
            && let Some(quote) = text.chars().next().filter(|c| ['\'', '"'].contains(c))
            && let Some(inner) = text[1..].strip_suffix(quote)
        {
            return Some(Filter::Search(inner.to_string()));
        }
        let is_column = |word: &str| {
            let word = word.trim_matches(['"', '`']);
            table.columns.iter().any(|c| c.name.eq_ignore_ascii_case(word))
        };
        let (mut symbol, mut operator, mut column) = (false, false, false);
        for (token, range) in tokens {
            let part = &text[range];
            match token {
                Token::Word if OPERATORS.iter().any(|o| o.eq_ignore_ascii_case(part)) => {
                    operator = true;
                }
                Token::Other if ["=", "<", ">"].contains(&part) => symbol = true,
                Token::Other if part == "~" => operator = true,
                _ => {}
            }
            column |= is_column(part);
        }
        // "this is it" is text, "name is null" is not.
        let is_condition = symbol || operator && column;
        Some(if is_condition { Filter::Sql(text.into()) } else { Filter::Search(text.into()) })
    }

    pub fn label(&self) -> String {
        match self {
            Filter::Sql(text) => text.clone(),
            Filter::Search(text) => format!("contains {text}"),
            Filter::Column { column, op, value } => match op {
                Op::Equals => format!("{column} = {value}"),
                Op::NotEquals => format!("{column} ≠ {value}"),
                Op::IsNull => format!("{column} is null"),
                Op::IsNotNull => format!("{column} is not null"),
            },
        }
    }
}

/// Something to put into the filter box.
#[derive(Clone, Debug, PartialEq)]
pub struct Suggestion {
    pub label: String,
    pub insert: String,
    /// The type, if this is a column.
    pub type_name: Option<String>,
}

/// Suggestions for the word of a condition that ends at `cursor`, and the
/// range they replace. Without a word there are only suggestions if `all`.
pub fn suggest(
    engine: Engine,
    table: &Table,
    text: &str,
    cursor: usize,
    all: bool,
) -> (Range<usize>, Vec<Suggestion>) {
    // Words that are followed by a value or a column.
    const OPENING: [&str; 17] = [
        "AND", "OR", "NOT", "WHERE", "LIKE", "ILIKE", "IN", "BETWEEN", "CASE", "WHEN", "THEN",
        "ELSE", "SIMILAR", "TO", "REGEXP", "GLOB", "ESCAPE",
    ];
    let before = &text[..cursor];
    let mut tokens: Vec<_> = Lexer { text: before, pos: 0, engine }.collect();
    let mut range = cursor..cursor;
    let mut needle = "";
    if let Some((token, last)) = tokens.last().cloned()
        && last.end == cursor
    {
        let part = &before[last.clone()];
        let quoted = part
            .strip_prefix(if engine == Engine::Mysql { '`' } else { '"' })
            .or_else(|| part.strip_prefix('`').filter(|_| engine == Engine::Sqlite));
        let word = match (token, quoted) {
            (Token::Word, _) if !part.starts_with(|c: char| c.is_ascii_digit()) => Some(part),
            // Still open.
            (_, Some(name)) if !name.ends_with(['"', '`']) => Some(name),
            (Token::Other, None) if part.len() == 1 && !["'", "\"", "`"].contains(&part) => None,
            _ => return (range, Vec::new()),
        };
        if let Some(word) = word {
            needle = word;
            let rest = &text[cursor..];
            let end = rest.find(|c: char| !c.is_alphanumeric() && c != '_').unwrap_or(rest.len());
            range = last.start..cursor + end;
            tokens.pop();
        }
    }
    if range.is_empty() && !all {
        return (range, Vec::new());
    }

    let previous = tokens.iter().rev().find(|(token, _)| *token != Token::Comment);
    let previous = previous.map(|(token, range)| (*token, before[range.clone()].to_uppercase()));
    let (columns, keywords): (bool, &[&str]) = match &previous {
        None => (true, &["NOT"]),
        Some((Token::Word, word)) if word == "IS" => (false, &["NULL", "NOT NULL"]),
        Some((Token::Word, word)) if word == "NOT" => (true, &["NULL", "LIKE", "IN", "BETWEEN"]),
        Some((Token::Word, word)) if OPENING.contains(&word.as_str()) => {
            (true, &["NOT", "NULL", "TRUE", "FALSE"])
        }
        Some((Token::Other, part)) if part.len() == 1 && part != ")" => {
            (true, &["NOT", "NULL", "TRUE", "FALSE"])
        }
        // After a value or a column.
        Some(_) => (
            false,
            &[
                "=", "<>", ">", "<", ">=", "<=", "LIKE", "ILIKE", "IN", "BETWEEN", "IS NULL",
                "IS NOT NULL", "NOT LIKE", "NOT IN", "AND", "OR",
            ],
        ),
    };

    let typed = needle.to_lowercase();
    let mut out = Vec::new();
    if columns {
        for column in &table.columns {
            let name = column.name.to_lowercase();
            if let Some(at) = name.find(&typed) {
                let rank = if name == typed { 0 } else { 1 + (at > 0) as u8 };
                out.push((rank, Suggestion {
                    label: column.name.clone(),
                    insert: readable(engine, &column.name),
                    type_name: Some(column.type_name.clone()),
                }));
            }
        }
        out.sort_by_key(|(rank, _)| *rank);
    }
    let mut out: Vec<_> = out.into_iter().map(|(_, suggestion)| suggestion).collect();
    // Match the case the user types in.
    let lower = !text.contains(|c: char| c.is_uppercase()) || needle.contains(char::is_lowercase);
    for keyword in keywords {
        let known = *keyword != "ILIKE" || engine == Engine::Postgres;
        if known && keyword.to_lowercase().starts_with(&typed) {
            let insert = if lower { keyword.to_lowercase() } else { keyword.to_string() };
            out.push(Suggestion { label: insert.clone(), insert, type_name: None });
        }
    }
    // Nothing to offer when the word is already complete.
    if out.len() == 1 && out[0].insert == text[range.clone()] {
        out.clear();
    }
    (range, out)
}

fn as_text(engine: Engine, expr: &str) -> String {
    match engine {
        Engine::Mysql => format!("CAST({expr} AS CHAR)"),
        _ => format!("CAST({expr} AS TEXT)"),
    }
}

fn contains(engine: Engine, expr: &str, value: &str) -> String {
    let escaped = value.replace('!', "!!").replace('%', "!%").replace('_', "!_");
    let pattern = literal(engine, &format!("%{escaped}%"));
    let operator = if engine == Engine::Postgres { "ILIKE" } else { "LIKE" };
    format!("{} {operator} {pattern} ESCAPE '!'", as_text(engine, expr))
}

/// Whether each condition stays in the parentheses it is put into. Otherwise it
/// would change which rows a page has, or run as a statement of its own.
pub fn check_filters(engine: Engine, filters: &[Filter]) -> Result<(), String> {
    for filter in filters {
        let Filter::Sql(text) = filter else { continue };
        let mut open = 0;
        for (token, range) in (Lexer { text, pos: 0, engine }) {
            match (token, &text[range]) {
                (Token::Semicolon, _) => {
                    return Err("The filter can only be one condition, without a “;”".into());
                }
                // MySQL runs what is in these.
                (Token::Comment | Token::Other, part)
                    if engine == Engine::Mysql
                        && (part.starts_with("/*!") || part.starts_with("/*M!")) =>
                {
                    return Err("The filter can't contain a “/*!” comment".into());
                }
                (Token::Other, "(") => open += 1,
                (Token::Other, ")") => open -= 1,
                _ => {}
            }
            if open < 0 {
                return Err("The filter has a “)” without a “(”".into());
            }
        }
        if open > 0 {
            return Err("The filter has a “(” without a “)”".into());
        }
    }
    Ok(())
}

fn condition(engine: Engine, table: &Table, filter: &Filter) -> String {
    let (name, op, value) = match filter {
        // Reported by whoever runs the query.
        Filter::Sql(_) if check_filters(engine, std::slice::from_ref(filter)).is_err() => {
            return "1 = 0".into();
        }
        Filter::Sql(text) => {
            // The newline keeps a trailing `--` comment from eating the `)`.
            return format!("({text}\n)");
        }
        Filter::Search(value) => {
            let parts: Vec<_> = table
                .columns
                .iter()
                .filter(|c| c.kind != Kind::Binary)
                .map(|c| contains(engine, &ident(engine, &c.name), value))
                .collect();
            // SQLite allows a chain of at most 1000.
            let groups: Vec<_> = parts.chunks(500).map(|group| group.join(" OR ")).collect();
            let any = groups.join(") OR (");
            let any = if groups.len() > 1 { format!("({any})") } else { any };
            return if parts.is_empty() { "1 = 0".into() } else { format!("({any})") };
        }
        Filter::Column { column, op, value } => (column, *op, value.as_str()),
    };
    let expr = ident(engine, name);
    let column = table.columns.iter().find(|c| &c.name == name);
    match op {
        Op::IsNull => format!("{expr} IS NULL"),
        Op::IsNotNull => format!("{expr} IS NOT NULL"),
        Op::Equals => equals(engine, column, &expr, value),
        // Rows without a value are not left out.
        Op::NotEquals => format!("({expr} IS NULL OR NOT {})", equals(engine, column, &expr, value)),
    }
}

/// Finds a value by the text it is shown as.
fn equals(engine: Engine, column: Option<&Column>, expr: &str, value: &str) -> String {
    let kind = column.map_or(Kind::Other, |c| c.kind);
    let type_name = column.map_or(String::new(), |c| c.type_name.to_ascii_lowercase());
    let text = literal(engine, value);
    let bytes = hex(value);
    match engine {
        // Only the text tells values of these types apart.
        Engine::Postgres if kind == Kind::Json || !is_comparable(&type_name) => {
            format!("{} = {text}", as_text(engine, expr))
        }
        // Anything but a quoted number would not be exact for `real`.
        Engine::Postgres => match bytes {
            Some(digits) if kind == Kind::Binary => format!("{expr} = '\\x{digits}'"),
            _ if kind == Kind::Integer && is_plain_number(value) => format!("{expr} = {value}"),
            _ => format!("{expr} = {text}"),
        },
        Engine::Mysql => match bytes {
            Some(digits) if kind == Kind::Binary => format!("{expr} = x'{digits}'"),
            // A document is never equal to a text, and rounded or incomplete
            // values are not what they look like.
            _ if kind == Kind::Json
                || type_name.starts_with("float")
                || kind == Kind::Temporal && value.contains("-00") =>
            {
                let cast = format!("CAST({expr} AS CHAR CHARACTER SET utf8mb4)");
                format!("{cast} = {text} COLLATE utf8mb4_bin")
            }
            _ if kind.is_numeric() && is_plain_number(value) => format!("{expr} = {value}"),
            _ => format!("{expr} = {text}"),
        },
        Engine::Sqlite => {
            let number = match value {
                "inf" => Some("9e999"),
                "-inf" => Some("-9e999"),
                _ => is_number(value).then_some(value),
            };
            // Without a type to go by, SQLite tells 5 from '5'.
            let untyped = type_name.is_empty() || type_name.contains("blob");
            let mut same = Vec::new();
            if let Some(number) = number.filter(|_| kind != Kind::Text) {
                same.push(format!("{expr} = {number}"));
            }
            if same.is_empty() || untyped {
                same.push(match value.contains('\0') {
                    true => {
                        let bytes: String = value.bytes().map(|b| format!("{b:02x}")).collect();
                        format!("{expr} = CAST(x'{bytes}' AS TEXT)")
                    }
                    false => format!("{expr} = {text}"),
                });
            }
            // Any column can hold bytes.
            same.extend(bytes.map(|digits| format!("{expr} = x'{digits}'")));
            if same.len() == 1 { same.remove(0) } else { format!("({})", same.join(" OR ")) }
        }
    }
}

/// Whether PostgreSQL can compare and sort values of this type.
fn is_comparable(type_name: &str) -> bool {
    const NOT: [&str; 18] = [
        "aclitem", "box", "cid", "circle", "gtsvector", "int2vector", "json", "jsonpath", "line",
        "lseg", "path", "pg_node_tree", "pg_snapshot", "point", "polygon", "txid_snapshot", "xid",
        "xml",
    ];
    !NOT.contains(&type_name.trim_end_matches("[]"))
}

/// Whether this can be how a number is shown. `007` is a text.
fn is_number(value: &str) -> bool {
    let digits = value.strip_prefix('-').unwrap_or(value).as_bytes();
    digits.first().is_some_and(u8::is_ascii_digit)
        && !(digits[0] == b'0' && digits.get(1).is_some_and(u8::is_ascii_digit))
        && value.parse::<f64>().is_ok_and(f64::is_finite)
}

fn is_plain_number(value: &str) -> bool {
    let digits = value.strip_prefix('-').unwrap_or(value);
    let mut parts = digits.splitn(2, '.');
    let whole = parts.next().unwrap_or("");
    !whole.is_empty()
        && whole.bytes().all(|b| b.is_ascii_digit())
        && parts.next().is_none_or(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()))
}

fn where_clause(engine: Engine, table: &Table, filters: &[Filter], extra: Option<String>) -> String {
    let conditions: Vec<_> =
        filters.iter().map(|f| condition(engine, table, f)).chain(extra).collect();
    if conditions.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conditions.join(" AND "))
    }
}

struct Order {
    /// Expressions in priority order, all in the same direction. That way an
    /// index on the sorted column also covers the tie-breaker, and the whole
    /// order can be flipped to read from the end.
    exprs: Vec<String>,
    descending: bool,
    /// Kind of the only expression, when its values are unique and never NULL.
    key: Option<Kind>,
}

/// The name SQLite's hidden row number goes by, if it can be reached.
fn rowid(engine: Engine, table: &Table) -> Option<&'static str> {
    (engine == Engine::Sqlite && table.has_rowid)
        .then_some(["rowid", "_rowid_", "oid"])
        .and_then(|names| {
            names.into_iter().find(|n| !table.columns.iter().any(|c| c.name.eq_ignore_ascii_case(n)))
        })
}

/// What to sort by after a column whose values repeat, when there is no key.
/// Only rows that are the same in every column may still be equal, because the
/// server returns equal rows in a different order each time.
fn tie_breaker(engine: Engine, table: &Table) -> Vec<String> {
    let columns: Vec<_> = table.columns.iter().map(|c| ident(engine, &c.name)).collect();
    match engine {
        _ if columns.is_empty() => Vec::new(),
        // The place of the row in the file.
        Engine::Postgres if table.has_rowid => vec!["tableoid".into(), "ctid".into()],
        Engine::Postgres => vec![format!("CAST(ROW({}) AS TEXT)", columns.join(", "))],
        // One short value, because the memory for sorting is small.
        Engine::Mysql => {
            let bytes = |c: &String| format!("IFNULL(HEX(CAST({c} AS BINARY)), '-')");
            let bytes: Vec<_> = columns.iter().map(bytes).collect();
            vec![format!("MD5(CONCAT_WS(',', {}))", bytes.join(", "))]
        }
        Engine::Sqlite => columns.iter().map(|c| format!("{c} COLLATE BINARY")).collect(),
    }
}

/// `INTEGER PRIMARY KEY` is the rowid itself.
pub fn has_rowid_alias(engine: Engine, table: &Table) -> bool {
    let has_rowid = engine == Engine::Sqlite && table.has_rowid;
    // It is never NULL. `INTEGER PRIMARY KEY DESC` can be, and is an ordinary column.
    has_rowid
        && matches!(table.primary_key()[..], [c] if c.type_name.eq_ignore_ascii_case("integer") && !c.nullable)
}

/// The row number, when none of the table's own columns holds it. It is the
/// last column of every page.
fn hidden_rowid(engine: Engine, table: &Table) -> Option<&'static str> {
    rowid(engine, table).filter(|_| !has_rowid_alias(engine, table))
}

fn order(engine: Engine, table: &Table, sort: Option<&Sort>) -> Order {
    let primary = table.primary_key();
    let single = match primary.as_slice() {
        [column] => Some(*column),
        _ => None,
    };
    let rowid = rowid(engine, table);
    let is_alias = has_rowid_alias(engine, table);
    let unique: Vec<String> = match rowid {
        Some(rowid) if !is_alias => vec![rowid.into()],
        _ => primary.iter().map(|c| ident(engine, &c.name)).collect(),
    };
    let unique_kind = match rowid {
        Some(_) => Some(Kind::Integer),
        None => single
            // MySQL sorts these by position, but compares them as text.
            .filter(|c| engine != Engine::Mysql || c.choices.is_empty())
            .map(|c| c.kind)
            .filter(|kind| matches!(kind, Kind::Integer | Kind::Uuid | Kind::Text)),
    };
    let unique = match unique.is_empty() && sort.is_some() {
        true => tie_breaker(engine, table),
        false => unique,
    };
    let Some(sort) = sort else {
        let key = unique_kind.filter(|_| unique.len() == 1);
        return Order { exprs: unique, descending: false, key };
    };
    let column = table.columns.iter().find(|c| c.name == sort.column);
    let mut expr = ident(engine, &sort.column);
    let comparable = column.is_none_or(|c| c.kind != Kind::Json && is_comparable(&c.type_name));
    if engine == Engine::Postgres && !comparable {
        expr = as_text(engine, &expr);
    }
    if unique.len() == 1 && unique[0] == expr {
        return Order { exprs: unique, descending: sort.descending, key: unique_kind };
    }
    let exprs = std::iter::once(expr.clone()).chain(unique.into_iter().filter(|e| *e != expr));
    Order { exprs: exprs.collect(), descending: sort.descending, key: None }
}

/// Whether pages of this request end with a hidden key column.
pub fn has_key(engine: Engine, table: &Table, sort: Option<&Sort>) -> bool {
    order(engine, table, sort).key.is_some()
}

pub fn page_columns(engine: Engine, request: &PageRequest) -> Vec<ColumnMeta> {
    let mut columns: Vec<_> = request
        .table
        .columns
        .iter()
        .map(|c| ColumnMeta {
            name: c.name.clone(),
            type_name: c.type_name.clone(),
            kind: c.kind,
        })
        .collect();
    if let Some(kind) = order(engine, &request.table, request.sort.as_ref()).key {
        columns.push(ColumnMeta { name: "key".into(), type_name: String::new(), kind });
    } else if hidden_rowid(engine, &request.table).is_some() {
        columns.push(ColumnMeta::new("key", "integer"));
    }
    columns
}

pub struct Page {
    pub sql: String,
    /// Rows come back last to first.
    pub reversed: bool,
}

/// Builds the query for one page.
///
/// `OFFSET` makes the server walk over every skipped row. So we start from
/// whichever is closest: the beginning, the end, or a row that is already
/// loaded and whose key is known.
pub fn page(engine: Engine, request: &PageRequest) -> Page {
    let PageRequest { table, filters, sort, offset, limit, total, anchor } = request;
    let (offset, mut limit) = (*offset, *limit);
    let mut order = order(engine, table, sort.as_ref());
    if engine == Engine::Postgres
        && order.exprs.is_empty()
        && table.has_rowid
        && !filters.is_empty()
    {
        // Several processes may look for the rows, and return them in the
        // order they happen to find them.
        order.exprs = tie_breaker(engine, table);
    }

    let mut skip = offset;
    let mut reversed = false;
    let mut extra = None;
    if let Some(total) = *total
        && !order.exprs.is_empty()
        && offset < total
    {
        let end = total.min(offset + limit);
        if total - end < skip {
            skip = total - end;
            limit = end - offset;
            reversed = true;
        }
    }
    if let (Some(anchor), Some(kind)) = (anchor, order.key) {
        let after = anchor.row <= offset;
        let distance = if after {
            Some(offset - anchor.row)
        } else {
            anchor.row.checked_sub(offset + request.limit)
        };
        if let Some(distance) = distance
            && distance < skip
            && match kind {
                Kind::Integer => is_plain_number(&anchor.key),
                // Could be a blob in a text column of SQLite.
                Kind::Text => engine != Engine::Sqlite || hex(&anchor.key).is_none(),
                _ => true,
            }
        {
            let value = match kind {
                Kind::Integer => anchor.key.clone(),
                _ => literal(engine, &anchor.key),
            };
            let symbol = match (after, order.descending) {
                (true, false) => ">=",
                (true, true) => "<=",
                (false, false) => "<",
                (false, true) => ">",
            };
            extra = Some(format!("{} {symbol} {value}", order.exprs[0]));
            skip = distance;
            limit = request.limit;
            reversed = !after;
        }
    }

    let mut columns: Vec<_> = table.columns.iter().map(|c| ident(engine, &c.name)).collect();
    if order.key.is_some() {
        columns.push(order.exprs[0].clone());
    } else if let Some(rowid) = hidden_rowid(engine, table) {
        columns.push(rowid.into());
    }
    if columns.is_empty() {
        columns.push("*".into());
    }
    let mut sql = format!(
        "SELECT {} FROM {}{}",
        columns.join(", "),
        table_name(engine, table),
        where_clause(engine, table, filters, extra),
    );
    if !order.exprs.is_empty() {
        let direction = if order.descending != reversed { " DESC" } else { "" };
        let terms: Vec<_> = order.exprs.iter().map(|e| format!("{e}{direction}")).collect();
        sql += &format!(" ORDER BY {}", terms.join(", "));
    }
    sql += &format!(" LIMIT {limit}");
    if skip > 0 {
        sql += &format!(" OFFSET {skip}");
    }
    Page { sql, reversed }
}

pub fn count(engine: Engine, table: &Table, filters: &[Filter]) -> String {
    format!(
        "SELECT count(*) FROM {}{}",
        table_name(engine, table),
        where_clause(engine, table, filters, None)
    )
}

/// These columns of the whole filtered and sorted table, for export.
pub fn export(
    engine: Engine,
    table: &Table,
    columns: &[ColumnMeta],
    filters: &[Filter],
    sort: Option<&Sort>,
) -> String {
    let columns: Vec<_> = columns.iter().map(|c| ident(engine, &c.name)).collect();
    let mut sql = format!(
        "SELECT {} FROM {}{}",
        if columns.is_empty() { "*".into() } else { columns.join(", ") },
        table_name(engine, table),
        where_clause(engine, table, filters, None),
    );
    // A view or table without a key keeps its natural order.
    if sort.is_some() || table.kind == TableKind::Table {
        let order = order(engine, table, sort);
        if !order.exprs.is_empty() {
            let direction = if order.descending { " DESC" } else { "" };
            let terms: Vec<_> = order.exprs.iter().map(|e| format!("{e}{direction}")).collect();
            sql += &format!(" ORDER BY {}", terms.join(", "));
        }
    }
    sql
}

// Changing rows

/// What tells a row apart from all others.
#[derive(Clone, Debug, PartialEq)]
pub enum Identity {
    /// SQLite's row number, in the last column of a page.
    RowId,
    /// The primary key, by the positions of its columns.
    Key(Vec<usize>),
    /// There is no key: only the values of all columns together.
    Values,
}

pub fn identity(engine: Engine, table: &Table) -> Identity {
    if hidden_rowid(engine, table).is_some() {
        return Identity::RowId;
    }
    let columns = 0..table.columns.len();
    let key: Vec<_> = columns.filter(|ix| table.columns[*ix].primary.is_some()).collect();
    if key.is_empty() { Identity::Values } else { Identity::Key(key) }
}

/// Why the rows of a table cannot be changed, if so.
pub fn read_only(engine: Engine, table: &Table) -> Option<&'static str> {
    if table.kind == TableKind::View {
        Some("This is a view. Change the rows in the table they come from.")
    } else if table.schema.as_deref().is_some_and(|schema| is_internal_schema(engine, schema)) {
        Some("This table belongs to the server and can't be edited here.")
    } else {
        None
    }
}

/// New values for some fields of one row, or its end.
#[derive(Clone, Debug, PartialEq)]
pub struct RowUpdate {
    /// For [`Identity::RowId`].
    pub rowid: Option<String>,
    /// All fields the way they were loaded.
    pub original: Vec<Option<String>>,
    pub changes: BTreeMap<usize, Option<String>>,
    /// Delete the row instead of changing it.
    pub delete: bool,
}

/// The fields of a new row that were filled in, by the positions of their
/// columns. The database decides about the others.
pub type NewRow = BTreeMap<usize, Option<String>>;

pub struct UpdateSql {
    /// Counts the rows that match, when that could be more than one.
    pub count: Option<String>,
    /// In PostgreSQL it returns the row as it is afterwards.
    pub update: String,
    /// Reads the row as it is afterwards.
    pub reload: Option<String>,
}

/// Catches what the server would accept in silence or explain badly.
pub fn check_value(engine: Engine, column: &Column, value: Option<&str>) -> Result<(), String> {
    let name = &column.name;
    let Some(value) = value else {
        return if column.nullable { Ok(()) } else { Err(format!("“{name}” can't be NULL")) };
    };
    if value.contains('\0') && engine != Engine::Mysql {
        return Err(format!("The value for “{name}” contains an invalid character"));
    }
    if column.kind == Kind::Binary && value.starts_with("0x") && hex(value).is_none() {
        return Err(format!("“{name}” holds bytes. Write them as 0x and pairs of 0–9, a–f."));
    }
    // SQLite stores any text in a number column. The others accept more ways
    // to write decimals than are known here.
    let checked = column.kind == Kind::Integer
        || column.kind == Kind::Number && engine == Engine::Sqlite;
    let number = value.trim().parse::<f64>().ok().filter(|number| number.is_finite());
    let is_bits = is_mysql_bit(engine, column) && !is_plain_number(value) && hex(value).is_none();
    if checked && number.is_none() || is_bits {
        return Err(format!("“{name}” needs a number"));
    }
    if column.kind == Kind::Integer {
        // MySQL rounds without a word, and SQLite only keeps the first digits.
        if engine == Engine::Mysql && number.is_some_and(|number| number.fract() != 0.) {
            return Err(format!("“{name}” needs a whole number"));
        }
        let digits = value.trim();
        if engine == Engine::Sqlite && is_plain_number(digits) && !digits.contains('.') && digits.parse::<i64>().is_err() {
            return Err(format!("The number for “{name}” is too large"));
        }
    }
    Ok(())
}

/// The digits of a complete `0x…` value.
fn hex(value: &str) -> Option<&str> {
    let digits = value.strip_prefix("0x")?;
    (digits.len() % 2 == 0 && digits.bytes().all(|b| b.is_ascii_hexdigit())).then_some(digits)
}

fn is_mysql_bit(engine: Engine, column: &Column) -> bool {
    engine == Engine::Mysql && column.type_name.to_ascii_lowercase().starts_with("bit")
}

/// Whether this is text from SQLite that is not all there: bytes that are not
/// UTF-8 were replaced, and a zero byte can't be written in SQL.
pub fn is_garbled(engine: Engine, text: &str) -> bool {
    engine == Engine::Sqlite && text.contains(['\u{fffd}', '\0'])
}

/// A condition that holds as long as the column still has the value that was
/// loaded. `None` when the loaded text does not say what the exact value is.
fn unchanged(engine: Engine, column: &Column, old: Option<&str>) -> Option<String> {
    let expr = ident(engine, &column.name);
    let Some(old) = old else { return Some(format!("{expr} IS NULL")) };
    let text = literal(engine, old);
    match engine {
        _ if is_abbreviated(old) || is_garbled(engine, old) => None,
        // The same text the server sent, whatever the type.
        Engine::Postgres => Some(match (column.kind, old) {
            (Kind::Bool, "true") => expr,
            (Kind::Bool, "false") => format!("NOT {expr}"),
            // With its schema, because a function that someone else put into the
            // database could be found instead.
            _ => format!("pg_catalog.format('%s', {expr}) = {text}"),
        }),
        Engine::Mysql => {
            let type_name = column.type_name.to_ascii_lowercase();
            let is_number = old.parse::<f64>().is_ok_and(f64::is_finite);
            if type_name.starts_with("vector") {
                None
            } else if type_name.starts_with("float") && is_number {
                // The server sends only the first six digits.
                Some(format!("ABS({expr} - ({old})) <= ABS({old}) * 1e-5"))
            } else if (type_name.starts_with("double") || type_name.contains("zerofill")) && is_number {
                // As text it has fewer digits than what the server sends.
                Some(format!("{expr} = {old}"))
            } else if is_mysql_bit(engine, column) && is_plain_number(old) {
                Some(format!("{expr} + 0 = {old}"))
            } else if let (Kind::Binary, Some(digits)) = (column.kind, hex(old)) {
                Some(format!("HEX({expr}) = '{}'", digits.to_uppercase()))
            } else {
                let cast = format!("CAST({expr} AS CHAR CHARACTER SET utf8mb4)");
                // Not even `utf8mb4_bin` tells spaces at the end apart.
                Some(format!("CAST({cast} AS BINARY) = CAST({text} AS BINARY)"))
            }
        }
        Engine::Sqlite => {
            // Otherwise the column decides whether `a` and `A` are the same.
            let mut same = format!("CAST({expr} AS TEXT) = {text} COLLATE BINARY");
            if let Some(digits) = hex(old) {
                same += &format!(" OR typeof({expr}) = 'blob' AND hex({expr}) = '{}'", digits.to_uppercase());
            } else if old.ends_with("inf") {
                same += &format!(" OR {expr} = {}", old.replace("inf", "9e999"));
            } else if old.parse::<f64>().is_ok_and(|n| n.is_finite()) {
                // Casting a number to text rounds it.
                same += &format!(" OR typeof({expr}) = 'real' AND {expr} = {old}");
            }
            Some(format!("({same})"))
        }
    }
}

/// The new value of a column the way it has to be written in SQL.
pub(super) fn new_value(engine: Engine, column: &Column, value: Option<&str>, is_new_row: bool) -> String {
    let Some(value) = value else { return "NULL".into() };
    let text = literal(engine, value);
    let digits = hex(value);
    let is_binary = column.kind == Kind::Binary;
    match engine {
        Engine::Postgres => match digits {
            Some(digits) if is_binary => format!("'\\x{digits}'"),
            _ => text,
        },
        Engine::Mysql => match digits {
            _ if is_mysql_bit(engine, column) && is_plain_number(value) => value.into(),
            Some(digits) if is_binary => format!("x'{digits}'"),
            _ => text,
        },
        Engine::Sqlite => {
            // Any column can hold any type. What was a text, number or blob
            // stays one where the column does not decide it.
            let expr = ident(engine, &column.name);
            let type_name = column.type_name.to_ascii_lowercase();
            let untyped = type_name.is_empty() || is_binary;
            let is_canonical = is_plain_number(value) && {
                let digits = value.trim_start_matches('-');
                digits == "0" || digits.starts_with("0.") || !digits.starts_with('0')
            };
            match digits {
                Some(digits) if is_new_row && untyped => format!("x'{digits}'"),
                None if is_new_row && untyped && is_canonical => value.into(),
                _ if is_new_row => text,
                Some(digits) if untyped => {
                    format!("CASE typeof({expr}) WHEN 'text' THEN {text} ELSE x'{digits}' END")
                }
                Some(digits) => {
                    format!("CASE typeof({expr}) WHEN 'blob' THEN x'{digits}' ELSE {text} END")
                }
                None if untyped && is_canonical => {
                    format!("CASE typeof({expr}) WHEN 'text' THEN {text} ELSE {value} END")
                }
                None => text,
            }
        }
    }
}

/// A condition on a column of the primary key.
fn key_term(engine: Engine, table: &Table, ix: usize, value: Option<&str>) -> String {
    let column = &table.columns[ix];
    let expr = ident(engine, &column.name);
    match value {
        Some(value) if is_mysql_bit(engine, column) => {
            format!("{expr} = {}", new_value(engine, column, Some(value), false))
        }
        // `0.1` as a number is not quite what a `real` holds.
        Some(value) if engine == Engine::Postgres && column.kind == Kind::Number => {
            format!("{expr} = {}", literal(engine, value))
        }
        Some(value) if engine == Engine::Mysql && column.type_name.starts_with("float") => {
            unchanged(engine, column, Some(value)).unwrap_or_else(|| "FALSE".into())
        }
        // Without a type, the number 5 and the text '5' are different keys that
        // look the same. Then both match, and nothing is changed.
        Some(value)
            if engine == Engine::Sqlite && column.type_name.is_empty() && is_plain_number(value) =>
        {
            format!("{expr} IN ({value}, {})", literal(engine, value))
        }
        Some(value) => condition(
            engine,
            table,
            &Filter::Column { column: column.name.clone(), op: Op::Equals, value: value.into() },
        ),
        None => format!("{expr} IS NULL"),
    }
}

fn rowid_term(engine: Engine, table: &Table, row: &RowUpdate) -> String {
    let name = hidden_rowid(engine, table).unwrap_or("rowid");
    // Without a number this matches nothing, as it should.
    let number = row.rowid.as_deref().filter(|n| is_plain_number(n)).unwrap_or("NULL");
    format!("{name} = {number}")
}

/// Rows deleted with one statement.
pub const DELETE_BATCH: usize = 200;

/// Builds the statement that deletes these rows. The first result counts the
/// rows that match, when that could be more than one for each of them.
pub fn delete(engine: Engine, table: &Table, rows: &[&RowUpdate]) -> (Option<String>, String) {
    let identity = identity(engine, table);
    let find = |row: &RowUpdate| {
        let old = |ix: usize| row.original.get(ix).and_then(|v| v.as_deref());
        let still = |ix: usize| unchanged(engine, &table.columns[ix], old(ix));
        let all = (0..table.columns.len()).filter_map(still);
        let terms: Vec<String> = match &identity {
            // SQLite gives the number of a deleted row to a new one.
            Identity::RowId => std::iter::once(rowid_term(engine, table, row)).chain(all).collect(),
            Identity::Key(key) => {
                key.iter().map(|ix| key_term(engine, table, *ix, old(*ix))).collect()
            }
            Identity::Values => all.collect(),
        };
        if terms.is_empty() { "1 = 1".into() } else { terms.join(" AND ") }
    };
    let find: Vec<_> = rows.iter().map(|row| find(row)).collect();
    let tail = format!("FROM {} WHERE {}", table_name(engine, table), find.join(" OR "));
    let count = (identity == Identity::Values).then(|| format!("SELECT count(*) {tail}"));
    (count, format!("DELETE {tail}"))
}

/// Deletes all rows that match the filters, apart from those in `except`.
pub fn delete_all(
    engine: Engine,
    table: &Table,
    filters: &[Filter],
    except: &[RowUpdate],
) -> String {
    let identity = identity(engine, table);
    let keep = except.iter().map(|row| {
        let old = |ix: usize| row.original.get(ix).and_then(|v| v.as_deref());
        let terms: Vec<String> = match &identity {
            Identity::RowId => vec![rowid_term(engine, table, row)],
            Identity::Key(key) => {
                key.iter().map(|ix| key_term(engine, table, *ix, old(*ix))).collect()
            }
            Identity::Values => (0..table.columns.len())
                .filter_map(|ix| unchanged(engine, &table.columns[ix], old(ix)))
                .collect(),
        };
        // Comparing with NULL is neither true nor false.
        format!("({}) IS NOT TRUE", if terms.is_empty() { "1 = 1".into() } else { terms.join(" AND ") })
    });
    let keep: Vec<_> = keep.collect();
    let keep = (!keep.is_empty()).then(|| keep.join(" AND "));
    let name = table_name(engine, table);
    format!("DELETE FROM {name}{}", where_clause(engine, table, filters, keep))
}

/// Builds the statement that adds a row. Where one column gives the order of
/// the rows, the second result is a query for its value in the new row; in
/// PostgreSQL the first statement returns it.
pub fn insert(
    engine: Engine,
    table: &Table,
    row: &NewRow,
    sort: Option<&Sort>,
) -> (String, Option<String>) {
    let name = table_name(engine, table);
    let columns: Vec<_> = row.keys().map(|ix| ident(engine, &table.columns[*ix].name)).collect();
    let values: Vec<_> = row
        .iter()
        .map(|(ix, value)| new_value(engine, &table.columns[*ix], value.as_deref(), true))
        .collect();
    let mut sql = match engine {
        _ if !row.is_empty() => {
            format!("INSERT INTO {name} ({}) VALUES ({})", columns.join(", "), values.join(", "))
        }
        Engine::Mysql => format!("INSERT INTO {name} () VALUES ()"),
        _ => format!("INSERT INTO {name} DEFAULT VALUES"),
    };
    let order = order(engine, table, sort);
    let Some(key) = order.key.map(|_| &order.exprs[0]) else { return (sql, None) };
    let find = match engine {
        Engine::Postgres => {
            sql += &format!(" RETURNING {key}");
            None
        }
        Engine::Sqlite if table.has_rowid => Some("SELECT last_insert_rowid()".into()),
        _ => {
            let column = table.columns.iter().position(|c| ident(engine, &c.name) == *key);
            match column.and_then(|ix| Some((ix, row.get(&ix)?.as_deref()?))) {
                Some((_, value)) => Some(format!("SELECT {}", literal(engine, value))),
                None if engine == Engine::Mysql => Some("SELECT nullif(LAST_INSERT_ID(), 0)".into()),
                None => None,
            }
        }
    };
    (sql, find)
}

/// Counts the rows that come after the one with this key, when the whole table
/// is shown in this order.
pub fn rows_after(engine: Engine, table: &Table, sort: Option<&Sort>, key: &str) -> Option<String> {
    let order = order(engine, table, sort);
    let value = match order.key? {
        Kind::Integer if is_plain_number(key) => key.into(),
        Kind::Integer => return None,
        _ => literal(engine, key),
    };
    let symbol = if order.descending { "<" } else { ">" };
    let (name, expr) = (table_name(engine, table), &order.exprs[0]);
    Some(format!("SELECT count(*) FROM {name} WHERE {expr} {symbol} {value}"))
}

/// What a new row gets where nothing is filled in, for display.
pub fn unset_label(column: &Column) -> String {
    let Some(default) = column.default.as_deref().filter(|_| !column.auto) else {
        let label = match (column.auto, column.nullable) {
            (true, _) => "auto",
            (false, true) => "NULL",
            (false, false) => "required",
        };
        return label.into();
    };
    // `'new'::text` is just `new`.
    let quoted = default.strip_prefix('\'').and_then(|rest| rest.split_once('\''));
    match quoted {
        Some((text, rest))
            if rest.is_empty() || rest.starts_with("::") && !rest.contains(['\'', '(', '|', '+']) =>
        {
            text.into()
        }
        _ if default.starts_with("NULL::") => "NULL".into(),
        _ => default.into(),
    }
}

/// Builds the statements that change one row, and nothing but that row.
pub fn update(engine: Engine, table: &Table, row: &RowUpdate) -> UpdateSql {
    let key_term = |ix: usize, value: Option<&str>| key_term(engine, table, ix, value);
    let old = |ix: usize| row.original.get(ix).and_then(|v| v.as_deref());
    let new = |ix: usize| row.changes.get(&ix).map_or(old(ix), |v| v.as_deref());
    let still = |ix: usize| unchanged(engine, &table.columns[ix], old(ix));
    let (find, find_again): (Vec<String>, Option<Vec<String>>) = match identity(engine, table) {
        Identity::RowId => {
            let term = rowid_term(engine, table, row);
            // The number can belong to another row by now: SQLite gives that of
            // a deleted row to a new one, and VACUUM can number all rows again.
            let has_key = (0..table.columns.len())
                .any(|ix| table.columns[ix].primary.is_some() && old(ix).is_some());
            let rest = (0..table.columns.len()).filter(|ix| {
                !has_key || table.columns[*ix].primary.is_some() || row.changes.contains_key(ix)
            });
            let rest = rest.filter_map(still);
            (std::iter::once(term.clone()).chain(rest).collect(), Some(vec![term]))
        }
        Identity::Key(key) => {
            let rest = row.changes.keys().filter(|ix| !key.contains(ix)).filter_map(|ix| still(*ix));
            (
                key.iter().map(|ix| key_term(*ix, old(*ix))).chain(rest).collect(),
                Some(key.iter().map(|ix| key_term(*ix, new(*ix))).collect()),
            )
        }
        Identity::Values => ((0..table.columns.len()).filter_map(still).collect(), None),
    };
    let find = if find.is_empty() { "1 = 1".into() } else { find.join(" AND ") };
    let name = table_name(engine, table);
    let sets: Vec<_> = row
        .changes
        .iter()
        .map(|(ix, value)| {
            let column = &table.columns[*ix];
            format!("{} = {}", ident(engine, &column.name), new_value(engine, column, value.as_deref(), false))
        })
        .collect();
    let columns: Vec<_> = table.columns.iter().map(|c| ident(engine, &c.name)).collect();
    let columns = columns.join(", ");
    let mut update = format!("UPDATE {name} SET {} WHERE {find}", sets.join(", "));
    if engine == Engine::Postgres {
        update += &format!(" RETURNING {columns}");
    }
    UpdateSql {
        count: find_again.is_none().then(|| format!("SELECT count(*) FROM {name} WHERE {find}")),
        update,
        reload: find_again
            .filter(|_| engine != Engine::Postgres)
            .map(|find| format!("SELECT {columns} FROM {name} WHERE {}", find.join(" AND "))),
    }
}

/// What has to run before the updates.
pub fn begin_update(engine: Engine) -> &'static [&'static str] {
    match engine {
        // Waiting for a lock would otherwise never end.
        Engine::Postgres => &["BEGIN", "SET LOCAL lock_timeout = '10s'"],
        Engine::Sqlite => &["BEGIN IMMEDIATE"],
        Engine::Mysql => &[
            "SET SESSION innodb_lock_wait_timeout = 10, lock_wait_timeout = 10",
            // Without the strict mode, values that don't fit are cut off or
            // turned into 0 in silence.
            "SET SESSION sql_mode = CONCAT('STRICT_ALL_TABLES,', \
             REPLACE(@@sql_mode, 'NO_BACKSLASH_ESCAPES', ''))",
            "START TRANSACTION",
        ],
    }
}

/// Names a row in an error message, such as `id = 5`.
pub fn describe_row(table: &Table, row: &RowUpdate) -> Option<String> {
    let columns = table.columns.iter().zip(&row.original);
    let key: Vec<_> = columns
        .filter(|(column, _)| column.primary.is_some())
        .map(|(column, value)| {
            let value: String = value.as_deref().unwrap_or("NULL").chars().take(60).collect();
            format!("{} = {value}", column.name)
        })
        .collect();
    if key.is_empty() { row.rowid.as_ref().map(|n| format!("rowid = {n}")) } else { Some(key.join(", ")) }
}

/// The values of MySQL's `enum('a','b')`.
pub fn enum_values(type_name: &str) -> Vec<String> {
    let Some(list) = type_name.strip_prefix("enum(").and_then(|rest| rest.strip_suffix(')')) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut rest = list;
    while let Some(quoted) = rest.strip_prefix('\'') {
        let mut value = String::new();
        let mut chars = quoted.char_indices().peekable();
        let mut end = quoted.len();
        while let Some((ix, c)) = chars.next() {
            if c != '\'' {
                value.push(c);
            } else if chars.next_if(|(_, c)| *c == '\'').is_some() {
                value.push('\'');
            } else {
                end = ix + 1;
                break;
            }
        }
        out.push(value);
        rest = quoted[end..].trim_start_matches(',');
    }
    out
}

// Scripts

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Token {
    Word,
    Semicolon,
    Comment,
    Other,
}

/// Splits SQL into just enough structure to find statement boundaries.
pub(super) struct Lexer<'a> {
    pub text: &'a str,
    pub pos: usize,
    pub engine: Engine,
}

impl Lexer<'_> {
    fn end_of(&self, from: usize, needle: &str) -> usize {
        self.text[from..].find(needle).map_or(self.text.len(), |ix| from + ix + needle.len())
    }

    fn quoted(&self, start: usize, quote: u8, backslash: bool) -> usize {
        let bytes = self.text.as_bytes();
        let mut pos = start + 1;
        while pos < bytes.len() {
            if bytes[pos] == b'\\' && backslash {
                pos += 2;
            } else if bytes[pos] == quote {
                // A doubled quote just starts the next quoted run.
                return pos + 1;
            } else {
                pos += 1;
            }
        }
        bytes.len()
    }

    fn block_comment(&self, start: usize) -> usize {
        let bytes = self.text.as_bytes();
        let nested = self.engine == Engine::Postgres;
        let (mut pos, mut depth) = (start + 2, 1);
        while pos + 1 < bytes.len() {
            match &bytes[pos..pos + 2] {
                b"*/" => {
                    depth -= 1;
                    pos += 2;
                    if depth == 0 {
                        return pos;
                    }
                }
                b"/*" if nested => {
                    depth += 1;
                    pos += 2;
                }
                _ => pos += 1,
            }
        }
        bytes.len()
    }

    /// End of a `$tag$ … $tag$` string starting at `start`.
    fn dollar_quoted(&self, start: usize) -> Option<usize> {
        let rest = &self.text[start + 1..];
        let tag = rest.find('$').map(|len| &rest[..len])?;
        let valid = tag.chars().all(|c| c.is_alphanumeric() || c == '_')
            && !tag.starts_with(|c: char| c.is_ascii_digit());
        valid.then(|| {
            let quote = &self.text[start..start + tag.len() + 2];
            self.end_of(start + quote.len(), quote)
        })
    }
}

impl Iterator for Lexer<'_> {
    type Item = (Token, Range<usize>);

    fn next(&mut self) -> Option<Self::Item> {
        let bytes = self.text.as_bytes();
        while self.pos < bytes.len() && bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
        let start = self.pos;
        let first = *bytes.get(start)?;
        let second = bytes.get(start + 1).copied().unwrap_or(0);
        let mysql = self.engine == Engine::Mysql;
        let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80;
        let (token, end) = match first {
            b';' => (Token::Semicolon, start + 1),
            // To MySQL, `5--1` is a calculation.
            b'-' if second == b'-' && !(mysql && bytes.get(start + 2).is_some_and(|b| *b > b' ')) => {
                (Token::Comment, self.end_of(start, "\n"))
            }
            b'#' if mysql => (Token::Comment, self.end_of(start, "\n")),
            // MySQL runs what is in `/*!40101 … */`.
            b'/' if mysql && ["/*!", "/*M!"].iter().any(|c| self.text[start..].starts_with(c)) => {
                (Token::Other, self.block_comment(start))
            }
            b'/' if second == b'*' => (Token::Comment, self.block_comment(start)),
            b'\'' => (Token::Other, self.quoted(start, b'\'', mysql)),
            b'"' => (Token::Other, self.quoted(start, b'"', mysql)),
            b'`' => (Token::Other, self.quoted(start, b'`', false)),
            b'[' if self.engine == Engine::Sqlite => (Token::Other, self.quoted(start, b']', false)),
            b'e' | b'E' if second == b'\'' && self.engine == Engine::Postgres => {
                (Token::Other, self.quoted(start + 1, b'\'', true))
            }
            b'$' if self.engine == Engine::Postgres => {
                (Token::Other, self.dollar_quoted(start).unwrap_or(start + 1))
            }
            _ if is_word(first) => {
                let len = bytes[start..].iter().take_while(|b| is_word(**b)).count();
                (Token::Word, start + len)
            }
            _ => (Token::Other, start + 1),
        };
        self.pos = end.min(bytes.len());
        Some((token, start..self.pos))
    }
}

/// Follows the blocks in the body of `CREATE TRIGGER`, `PROCEDURE` and friends,
/// to tell which semicolons are inside of them.
#[derive(Default)]
struct Blocks {
    started: bool,
    is_create: bool,
    kind: Option<BodyKind>,
    /// The open blocks, and whether each is the `CASE` of a value.
    open: Vec<bool>,
    parens: i32,
    /// Whether a statement of the body can begin here.
    at_start: bool,
    after_end: bool,
    after_dot: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum BodyKind {
    /// `BEGIN … END`
    Blocks,
    /// `CREATE RULE … DO (…; …)`
    Rule,
    None,
}

impl Blocks {
    fn ends_statement(&self) -> bool {
        self.open.is_empty() && !(self.kind == Some(BodyKind::Rule) && self.parens > 0)
    }

    fn add(&mut self, token: Token, text: &str) {
        let after_end = std::mem::replace(&mut self.after_end, false);
        let after_dot = std::mem::replace(&mut self.after_dot, text == ".");
        let at_start = std::mem::replace(&mut self.at_start, false);
        if token != Token::Word {
            match text {
                "(" => self.parens += 1,
                ")" => self.parens -= 1,
                _ => {}
            }
            self.at_start = matches!(text, ";" | ":") || text == ")" && self.open.is_empty();
            self.started = true;
            return;
        }
        let word = text.to_ascii_uppercase();
        if !std::mem::replace(&mut self.started, true) {
            self.is_create = word == "CREATE";
        }
        if !self.is_create || after_dot {
            return;
        }
        let Some(kind) = self.kind else {
            self.kind = match word.as_str() {
                "TRIGGER" | "PROCEDURE" | "FUNCTION" | "EVENT" => Some(BodyKind::Blocks),
                "RULE" => Some(BodyKind::Rule),
                "TABLE" | "VIEW" | "INDEX" | "DATABASE" | "SCHEMA" | "TYPE" | "SEQUENCE" | "USER"
                | "ROLE" | "SERVER" | "DOMAIN" => Some(BodyKind::None),
                _ => None,
            };
            return;
        };
        if kind != BodyKind::Blocks {
            return;
        }
        match word.as_str() {
            // `END IF` was closed by its first word.
            "IF" | "LOOP" | "WHILE" | "REPEAT" | "CASE" if after_end => {}
            "BEGIN" => {
                self.open.push(false);
                self.at_start = true;
            }
            "CASE" => self.open.push(!at_start),
            "IF" | "WHILE" if at_start => self.open.push(false),
            "LOOP" | "REPEAT" if at_start => {
                self.open.push(false);
                self.at_start = true;
            }
            "END" => {
                self.open.pop();
                self.after_end = true;
            }
            "THEN" | "ELSE" | "DO" => self.at_start = self.open.last() != Some(&true),
            // What can be right before a body that is not in `BEGIN … END`.
            "ROW" | "DETERMINISTIC" | "SQL" | "DATA" | "INVOKER" | "DEFINER" => {
                self.at_start = self.open.is_empty();
            }
            _ => {}
        }
    }
}

/// Byte ranges of the statements in `text`, without their semicolons.
pub fn split(engine: Engine, text: &str) -> Vec<Range<usize>> {
    let mut statements = Vec::new();
    let mut current: Option<Range<usize>> = None;
    let mut blocks = Blocks::default();
    // Set by a `DELIMITER` line, which scripts for MySQL have around procedures.
    let mut delimiter: Option<&str> = None;
    let mut lexer = Lexer { text, pos: 0, engine };
    while let Some((token, range)) = lexer.next() {
        if token == Token::Comment {
            continue;
        }
        if engine == Engine::Mysql
            && current.is_none()
            && text[range.clone()].eq_ignore_ascii_case("DELIMITER")
        {
            lexer.pos = lexer.end_of(range.end, "\n");
            let new = text[range.end..lexer.pos].split_whitespace().next();
            delimiter = new.filter(|new| *new != ";");
            continue;
        }
        if let Some(delimiter) = delimiter {
            // It can also be at the end of a word, as in `END$$`.
            let quoted = token == Token::Other && range.len() > 1;
            let found = (!quoted)
                .then(|| range.clone().find(|ix| text.as_bytes()[*ix..].starts_with(delimiter.as_bytes())))
                .flatten();
            let end = found.unwrap_or(range.end);
            if end > range.start {
                current = Some(current.map_or(range.start, |current| current.start)..end);
            }
            if found.is_some() {
                statements.extend(current.take());
                lexer.pos = end + delimiter.len();
            }
            continue;
        }
        if token == Token::Semicolon && blocks.ends_statement() {
            statements.extend(current.take());
            blocks = Blocks::default();
            continue;
        }
        blocks.add(token, &text[range.clone()]);
        match &mut current {
            Some(current) => current.end = range.end,
            None => current = Some(range),
        }
    }
    statements.extend(current);
    statements
}

/// The statement around the cursor: the one containing it, the one that begins
/// on this line or right below it, or else the one that ends before it.
pub fn statement_at(engine: Engine, text: &str, cursor: usize) -> Option<Range<usize>> {
    let statements = split(engine, text);
    let ix = statements.partition_point(|range| range.start <= cursor);
    let before = ix.checked_sub(1).and_then(|ix| statements.get(ix));
    let next = statements.get(ix);
    if let (Some(before), Some(next)) = (before, next)
        && cursor > before.end
    {
        let line = text[..cursor].rfind('\n').map_or(0, |ix| ix + 1);
        // Such as in the comment above it.
        let is_near = text[line..next.start].split('\n').rev().skip(1).all(|l| !l.trim().is_empty());
        if line > before.end && is_near {
            return Some(next.clone());
        }
    }
    before.or(next).cloned()
}

fn first_words(statement: &str) -> (String, String) {
    let mut words = Lexer { text: statement, pos: 0, engine: Engine::Postgres }
        .filter(|(token, _)| *token == Token::Word)
        .map(|(_, range)| statement[range].to_ascii_uppercase());
    (words.next().unwrap_or_default(), words.next().unwrap_or_default())
}

pub fn returns_rows(statement: &str) -> bool {
    let (first, _) = first_words(statement);
    match first.as_str() {
        "SELECT" | "WITH" | "VALUES" | "TABLE" | "SHOW" | "EXPLAIN" | "FETCH" => true,
        "INSERT" | "UPDATE" | "DELETE" | "MERGE" => {
            Lexer { text: statement, pos: 0, engine: Engine::Postgres }.any(|(token, range)| {
                token == Token::Word && statement[range].eq_ignore_ascii_case("returning")
            })
        }
        _ => false,
    }
}

/// Whether the statement only asks for rows. Says no when in doubt, such as
/// for functions that are not known, because those can do anything.
pub fn only_reads(engine: Engine, statement: &str) -> bool {
    let (first, _) = first_words(statement);
    if !matches!(first.as_str(), "SELECT" | "WITH" | "VALUES" | "TABLE" | "SHOW" | "EXPLAIN" | "DESCRIBE" | "DESC") {
        return false;
    }
    let mut after_dot = false;
    for (token, range) in (Lexer { text: statement, pos: 0, engine }) {
        let text = &statement[range.clone()];
        let called = statement[range.end..].trim_start().starts_with('(');
        let after_dot = std::mem::replace(&mut after_dot, text == ".");
        let changes = match token {
            Token::Word => match text.to_ascii_lowercase().as_str() {
                "update" | "delete" | "merge" | "into" | "create" | "execute" | "refresh" => true,
                // There are functions with these names.
                "insert" | "replace" => !called,
                word => called && (after_dot || !is_harmless(word)),
            },
            // MySQL runs what is in this comment.
            Token::Other if text.starts_with("/*") => true,
            Token::Other => called && text.starts_with(['"', '`', '[']) && text.len() > 1,
            _ => false,
        };
        if changes {
            return false;
        }
    }
    true
}

/// Whether nothing is changed by `word(…)`: a keyword or a well-known function.
fn is_harmless(word: &str) -> bool {
    const KNOWN: &[&str] = &[
        "any_value", "array_length", "array_position", "array_to_string", "ascii", "bit_length",
        "bool_and", "bool_or", "btrim", "cardinality", "ceiling", "char_length", "character_length",
        "chr", "col_description", "cos", "current_setting", "date", "dayname", "dayofmonth",
        "dayofweek", "dayofyear", "every", "exp", "field", "filter", "find_in_set", "format",
        "format_type", "from_days", "hour", "initcap", "json_array", "json_array_elements",
        "json_array_length", "json_arrayagg", "json_each", "json_each_text", "json_group_array",
        "json_group_object", "json_length", "json_object_agg", "json_object_keys", "json_objectagg",
        "json_type", "json_unquote", "json_valid", "jsonb", "jsonb_array_elements",
        "jsonb_array_elements_text", "jsonb_array_length", "jsonb_each", "jsonb_each_text",
        "jsonb_object_agg", "jsonb_object_keys", "jsonb_pretty", "jsonb_typeof", "last_day", "ln",
        "locate", "log", "log10", "log2", "lpad", "ltrim", "make_date", "make_interval", "md5",
        "microsecond", "minute", "mode", "monthname", "nvarchar", "obj_description", "octet_length",
        "percentile_cont", "percentile_disc", "pg_database_size", "pg_get_constraintdef",
        "pg_get_functiondef", "pg_get_indexdef", "pg_get_viewdef", "pg_indexes_size",
        "pg_relation_size", "pg_size_pretty", "pg_table_size", "pg_total_relation_size", "pi", "pow",
        "power", "quarter", "quote", "radians", "regexp_count", "regexp_like", "regexp_match",
        "regexp_matches", "regexp_split_to_array", "regexp_split_to_table", "regexp_substr",
        "reverse", "rollup", "row_to_json", "rpad", "rtrim", "sec_to_time", "second", "sets", "sha1",
        "sha2", "sign", "sin", "sleep", "sqrt", "starts_with", "stddev", "stddev_pop", "stddev_samp",
        "str_to_date", "string_to_array", "strpos", "substring_index", "tan", "time_format",
        "time_to_sec", "timediff", "timestamp", "timestampadd", "timestampdiff", "to_days", "to_json",
        "to_jsonb", "to_number", "translate", "trunc", "truncate", "typeof", "unhex", "unicode",
        "var_pop", "var_samp", "variance", "version", "week", "weekday", "within", "yearweek",
    ];
    let engines = [Engine::Sqlite, Engine::Postgres, Engine::Mysql];
    needs_quotes(word)
        || KNOWN.binary_search(&word).is_ok()
        || engines.iter().any(|engine| complete::functions(*engine).any(|known| known == word))
}

/// The first words of a statement in upper case.
fn leading_words(statement: &str) -> Vec<String> {
    Lexer { text: statement, pos: 0, engine: Engine::Postgres }
        .filter(|(token, _)| *token == Token::Word)
        .take(5)
        .map(|(_, range)| statement[range].to_ascii_uppercase())
        .collect()
}

/// `Some(true)` if the statement opens a transaction in PostgreSQL, or goes on
/// with a new one. `Some(false)` if it ends one.
pub fn transaction_effect(statement: &str) -> Option<bool> {
    let words = leading_words(statement);
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    match words[..] {
        ["BEGIN", ..] | ["START", "TRANSACTION", ..] => Some(true),
        ["PREPARE", "TRANSACTION", ..] => Some(false),
        ["COMMIT" | "ROLLBACK", "PREPARED", ..] => None,
        ["ROLLBACK" | "ABORT", "TO", ..] | ["ROLLBACK", "WORK" | "TRANSACTION", "TO", ..] => None,
        ["COMMIT" | "END" | "ROLLBACK" | "ABORT", ref rest @ ..] => {
            Some(rest.windows(2).any(|pair| pair == ["AND", "CHAIN"]))
        }
        _ => None,
    }
}

/// Whether the statement is meant to keep what a transaction has done.
pub fn commits(statement: &str) -> bool {
    transaction_effect(statement).is_some()
        && matches!(first_words(statement).0.as_str(), "COMMIT" | "END" | "PREPARE")
}

/// Whether later statements on the same connection depend on this one, such
/// as `USE`, `SET` or a temporary table.
pub fn changes_session(statement: &str) -> bool {
    let words = leading_words(statement);
    match words.first().map(String::as_str) {
        Some("SET" | "USE" | "ATTACH" | "PRAGMA" | "PREPARE" | "LOCK" | "DECLARE") => true,
        Some("CREATE") => words.iter().any(|word| word == "TEMP" || word == "TEMPORARY"),
        _ => false,
    }
}

/// Whether this is a `COPY` whose data goes through the connection.
pub fn copies_through_client(statement: &str) -> bool {
    let words: Vec<String> = Lexer { text: statement, pos: 0, engine: Engine::Postgres }
        .filter(|(token, _)| *token == Token::Word)
        .map(|(_, range)| statement[range].to_ascii_uppercase())
        .collect();
    words.first().is_some_and(|word| word == "COPY")
        && words.windows(2).any(|pair| pair == ["FROM", "STDIN"] || pair == ["TO", "STDOUT"])
}

/// What to tell the user after a statement that returned no rows.
pub fn summary(statement: &str, affected: u64) -> String {
    let (first, _) = first_words(statement);
    let verb = match first.as_str() {
        "INSERT" | "REPLACE" => "inserted",
        "UPDATE" => "updated",
        "DELETE" => "deleted",
        "MERGE" => "merged",
        _ => return "Done".into(),
    };
    format!("{affected} {} {verb}", if affected == 1 { "row" } else { "rows" })
}

/// Whether the statement can change which tables or columns exist.
pub fn changes_schema(statement: &str) -> bool {
    matches!(first_words(statement).0.as_str(), "CREATE" | "ALTER" | "DROP" | "RENAME" | "TRUNCATE")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Anchor, schema::Column};
    use std::sync::Arc;

    fn table(engine: Engine) -> Table {
        let column = |name: &str, type_name: &str, pk: Option<u32>| Column {
            name: name.into(),
            type_name: type_name.into(),
            kind: Kind::from_type_name(type_name),
            nullable: pk.is_none(),
            default: None,
            auto: false,
            primary: pk,
            choices: Vec::new(),
        };
        Table {
            schema: (engine != Engine::Sqlite).then(|| "public".to_string()),
            name: "users".into(),
            kind: TableKind::Table,
            columns: vec![column("id", "integer", Some(1)), column("na\"me", "text", None)],
            estimate: None,
            has_rowid: engine == Engine::Sqlite,
        }
    }

    fn request(offset: u64, total: Option<u64>, anchor: Option<(u64, &str)>) -> PageRequest {
        PageRequest {
            table: Arc::new(table(Engine::Postgres)),
            filters: vec![],
            sort: None,
            offset,
            limit: 100,
            total,
            anchor: anchor.map(|(row, key)| Anchor { row, key: key.into() }),
        }
    }

    fn tail(request: &PageRequest) -> (String, bool) {
        let page = page(Engine::Postgres, request);
        (page.sql.split_once("\"users\"").unwrap().1.trim().to_string(), page.reversed)
    }

    #[test]
    fn reserved_words_are_sorted() {
        for word in ["all", "order", "user", "with", "table", "groups"] {
            assert!(is_reserved(word), "{word}");
        }
        assert!(!is_reserved("users"));
        for word in ["analyze", "interval", "range", "returning", "zerofill"] {
            assert!(needs_quotes(word), "{word}");
        }
        assert_eq!(readable(Engine::Mysql, "Condition"), "`Condition`");
        assert_eq!(readable(Engine::Mysql, "name"), "name");
    }

    #[test]
    fn pages_start_from_the_closest_point() {
        assert_eq!(tail(&request(0, None, None)).0, "ORDER BY \"id\" LIMIT 100");
        assert_eq!(tail(&request(500, None, None)).0, "ORDER BY \"id\" LIMIT 100 OFFSET 500");
        // From the end, including a short last page.
        assert_eq!(
            tail(&request(900, Some(950), None)),
            ("ORDER BY \"id\" DESC LIMIT 50".into(), true)
        );
        assert_eq!(
            tail(&request(700, Some(1000), None)),
            ("ORDER BY \"id\" DESC LIMIT 100 OFFSET 200".into(), true)
        );
        // From a loaded row before and after the page.
        assert_eq!(
            tail(&request(500, Some(1000), Some((400, "401")))),
            ("WHERE \"id\" >= 401 ORDER BY \"id\" LIMIT 100 OFFSET 100".into(), false)
        );
        assert_eq!(
            tail(&request(500, Some(1000), Some((600, "601")))),
            ("WHERE \"id\" < 601 ORDER BY \"id\" DESC LIMIT 100".into(), true)
        );
    }

    #[test]
    fn sorting_adds_a_tie_breaker() {
        let mut request = request(0, None, None);
        request.sort = Some(Sort { column: "na\"me".into(), descending: true });
        assert_eq!(tail(&request).0, "ORDER BY \"na\"\"me\" DESC, \"id\" DESC LIMIT 100");
        assert!(!has_key(Engine::Postgres, &request.table, request.sort.as_ref()));
        request.sort = Some(Sort { column: "id".into(), descending: true });
        request.offset = 100;
        request.anchor = Some(Anchor { row: 100, key: "7".into() });
        assert_eq!(tail(&request).0, "WHERE \"id\" <= 7 ORDER BY \"id\" DESC LIMIT 100");
    }

    #[test]
    fn manages_databases() {
        assert_eq!(create_database(Engine::Postgres, "a\"b"), "CREATE DATABASE \"a\"\"b\"");
        assert_eq!(create_database(Engine::Mysql, "a`b"), "CREATE DATABASE `a``b`");
        assert_eq!(
            drop_database(Engine::Postgres, "x", true),
            "DROP DATABASE \"x\" WITH (FORCE)"
        );
        assert_eq!(drop_database(Engine::Mysql, "x", true), "DROP DATABASE `x`");
        assert!(check_database_name(Engine::Postgres, "").is_err());
        assert!(check_database_name(Engine::Postgres, &"é".repeat(32)).is_err());
        assert!(check_database_name(Engine::Postgres, &"e".repeat(63)).is_ok());
        assert!(is_system_database(Engine::Postgres, "postgres"));
        assert!(!is_system_database(Engine::Mysql, "postgres"));
        assert!(!is_internal_database(Engine::Postgres, "postgres"));
        assert!(is_internal_database(Engine::Postgres, "template1"));
        assert!(is_internal_database(Engine::Mysql, "sys"));
        assert!(is_internal_schema(Engine::Postgres, "pg_catalog"));
        assert!(!is_internal_schema(Engine::Postgres, "public"));
    }

    #[test]
    fn exports_chosen_columns() {
        let table = table(Engine::Sqlite);
        let columns = [ColumnMeta::new("na\"me", "text")];
        let sql = export(Engine::Sqlite, &table, &columns, &[], None);
        assert!(sql.starts_with("SELECT \"na\"\"me\" FROM "), "{sql}");
        // Still in the order of the key that is left out.
        assert!(sql.ends_with(" ORDER BY \"id\""), "{sql}");
    }

    #[test]
    fn drops_tables() {
        let mut view = table(Engine::Postgres);
        view.name = "a\"b".into();
        view.kind = TableKind::View;
        let table = table(Engine::Postgres);
        let name = table_name(Engine::Postgres, &table);
        let both = [(&table, "TABLE"), (&view, "VIEW")];
        let sql = drop_tables(Engine::Postgres, &both, false);
        assert!(sql[2].starts_with("DROP VIEW ") && sql[2].ends_with("\"a\"\"b\""), "{sql:?}");
        assert_eq!(sql[3..], [format!("DROP TABLE {name}"), "COMMIT".into()]);
        let sql = drop_tables(Engine::Postgres, &both, true);
        assert_eq!(sql[3], format!("DROP TABLE IF EXISTS {name} CASCADE"));
        let sql = drop_tables(Engine::Mysql, &both, false);
        assert!(sql[2].starts_with("DROP TABLE") && sql[3].starts_with("DROP VIEW"));
    }

    #[test]
    fn filters_are_escaped() {
        let table = table(Engine::Postgres);
        let sql = |engine, column: &str, op, value: &str| {
            let filter =
                Filter::Column { column: column.into(), op, value: value.into() };
            condition(engine, &table, &filter)
        };
        assert_eq!(sql(Engine::Postgres, "id", Op::Equals, "5"), "\"id\" = 5");
        assert_eq!(sql(Engine::Postgres, "id", Op::Equals, "5; --"), "\"id\" = '5; --'");
        assert_eq!(sql(Engine::Mysql, "id", Op::Equals, "\\' OR 1"), "`id` = '\\\\'' OR 1'");
        let search = condition(Engine::Sqlite, &table, &Filter::Search("50%".into()));
        assert!(search.starts_with("(CAST(\"id\" AS TEXT) LIKE '%50!%%' ESCAPE '!' OR "), "{search}");
    }

    #[test]
    fn conditions_stay_in_their_place() {
        let check = |engine, text: &str| check_filters(engine, &[Filter::Sql(text.into())]).is_ok();
        for text in ["id = 1", "id in (1, (2)) -- )", "a = ')' or b = ';'", "id = 1 /* ; ) */"] {
            assert!(check(Engine::Postgres, text), "{text}");
        }
        assert!(check(Engine::Mysql, "a = 'x\\') or (b'"));
        for text in ["id = 1) or (1 = 1", "id = 1); delete from t; select (1", "id in (1", "id = 1; x"] {
            assert!(!check(Engine::Sqlite, text), "{text}");
            let filter = Filter::Sql(text.into());
            assert_eq!(condition(Engine::Sqlite, &table(Engine::Sqlite), &filter), "1 = 0");
        }
        assert!(!check(Engine::Sqlite, "a = 'x\\') or (b'"));
        assert!(!check(Engine::Mysql, "a = 1 /*! ) or (1 = 1 */"));
    }

    #[test]
    fn tells_conditions_from_text() {
        let table = table(Engine::Postgres);
        let parse = |text: &str| Filter::parse(Engine::Postgres, &table, text);
        for text in ["id = 5", "id>5", "lower(\"na\"\"me\") = 'x'", "ID is null", "not id in (1, 2)"] {
            assert_eq!(parse(text), Some(Filter::Sql(text.into())), "{text}");
        }
        // A misspelled column should be reported, not looked for.
        assert_eq!(parse("ix = 5"), Some(Filter::Sql("ix = 5".into())));
        assert_eq!(parse(" WHERE id < 5 ; "), Some(Filter::Sql("id < 5".into())));
        for text in ["alice", "user5@example.com", "this is it", "a-b_c", "id", "it's", "50%"] {
            assert_eq!(parse(text), Some(Filter::Search(text.into())), "{text}");
        }
        assert_eq!(parse("'a = b'"), Some(Filter::Search("a = b".into())));
        assert_eq!(parse("  "), None);
        assert_eq!(parse(";"), None);
    }

    #[test]
    fn updates_one_row() {
        let row = |rowid: Option<&str>, original: &[Option<&str>], changes: &[(usize, Option<&str>)]| RowUpdate {
            rowid: rowid.map(str::to_string),
            original: original.iter().map(|v| v.map(str::to_string)).collect(),
            changes: changes.iter().map(|(ix, v)| (*ix, v.map(str::to_string))).collect(),
            delete: false,
        };
        let edit = row(None, &[Some("5"), Some("O'Neil")], &[(1, Some("x\\'y"))]);
        let sql = update(Engine::Postgres, &table(Engine::Postgres), &edit);
        assert_eq!(
            sql.update,
            "UPDATE \"public\".\"users\" SET \"na\"\"me\" = 'x\\''y' WHERE \"id\" = 5 \
             AND pg_catalog.format('%s', \"na\"\"me\") = 'O''Neil' RETURNING \"id\", \"na\"\"me\""
        );
        assert!(sql.count.is_none() && sql.reload.is_none());
        let sql = update(Engine::Mysql, &table(Engine::Mysql), &edit);
        assert_eq!(
            sql.update,
            "UPDATE `public`.`users` SET `na\"me` = 'x\\\\''y' WHERE `id` = 5 AND \
             CAST(CAST(`na\"me` AS CHAR CHARACTER SET utf8mb4) AS BINARY) = CAST('O''Neil' AS BINARY)"
        );
        assert!(sql.reload.unwrap().ends_with(" WHERE `id` = 5"));

        // A changed key is found by its old value, and read by its new one.
        let rekey = row(None, &[Some("5"), None], &[(0, Some("6")), (1, None)]);
        let sql = update(Engine::Sqlite, &table(Engine::Sqlite), &rekey);
        assert_eq!(
            sql.update,
            "UPDATE \"users\" SET \"id\" = '6', \"na\"\"me\" = NULL WHERE \"id\" = 5 AND \"na\"\"me\" IS NULL"
        );
        assert!(sql.reload.unwrap().ends_with(" WHERE \"id\" = 6"));

        let mut plain = table(Engine::Sqlite);
        plain.columns[0].primary = None;
        assert_eq!(identity(Engine::Sqlite, &plain), Identity::RowId);
        let edit = row(Some("9"), &[Some("5"), None], &[(1, Some(""))]);
        let sql = update(Engine::Sqlite, &plain, &edit);
        // All values, because the number can belong to another row by now.
        assert!(sql.update.contains(" WHERE rowid = 9 AND (CAST(\"id\" AS TEXT) = '5' COLLATE BINARY OR "), "{}", sql.update);
        assert!(sql.update.ends_with(" AND \"na\"\"me\" IS NULL"), "{}", sql.update);
        // The row number has to be there for any order.
        let mut sorted = request(0, None, None);
        sorted.table = Arc::new(plain);
        sorted.sort = Some(Sort { column: "id".into(), descending: false });
        assert!(page(Engine::Sqlite, &sorted).sql.starts_with("SELECT \"id\", \"na\"\"me\", rowid FROM"));
        assert_eq!(page_columns(Engine::Sqlite, &sorted).len(), 3);

        // Without a key, all values together have to match one row.
        let mut plain = table(Engine::Postgres);
        plain.columns[0].primary = None;
        assert_eq!(identity(Engine::Postgres, &plain), Identity::Values);
        let edit = row(None, &[Some("5"), None], &[(1, Some("a"))]);
        let sql = update(Engine::Postgres, &plain, &edit);
        let find = "WHERE pg_catalog.format('%s', \"id\") = '5' AND \"na\"\"me\" IS NULL";
        assert!(sql.count.unwrap().ends_with(find) && sql.update.contains(find));
    }

    #[test]
    fn adds_and_deletes_rows() {
        let row = |id: &str, name: Option<&str>| RowUpdate {
            rowid: Some("9".into()),
            original: vec![Some(id.into()), name.map(str::to_string)],
            changes: BTreeMap::new(),
            delete: true,
        };
        let (one, two) = (row("5", None), row("6", Some("a")));
        // The key is enough, and there is nothing to count.
        let (count, sql) = delete(Engine::Postgres, &table(Engine::Postgres), &[&one, &two]);
        assert_eq!(sql, "DELETE FROM \"public\".\"users\" WHERE \"id\" = 5 OR \"id\" = 6");
        assert!(count.is_none());
        let mut plain = table(Engine::Sqlite);
        plain.columns[0].primary = None;
        let (count, sql) = delete(Engine::Sqlite, &plain, &[&one]);
        assert!(sql.ends_with(" WHERE rowid = 9 AND (CAST(\"id\" AS TEXT) = '5' COLLATE BINARY OR \
                               typeof(\"id\") = 'real' AND \"id\" = 5) AND \"na\"\"me\" IS NULL"), "{sql}");
        assert!(count.is_none());
        let mut plain = table(Engine::Postgres);
        plain.columns[0].primary = None;
        let (count, sql) = delete(Engine::Postgres, &plain, &[&one]);
        let find = "WHERE pg_catalog.format('%s', \"id\") = '5' AND \"na\"\"me\" IS NULL";
        assert!(count.unwrap().ends_with(find) && sql.ends_with(find));

        let new: NewRow = [(1, Some("x'y".to_string()))].into();
        let insert = |engine, row: &NewRow| insert(engine, &table(engine), row, None);
        let (sql, key) = insert(Engine::Postgres, &new);
        assert_eq!(
            sql,
            "INSERT INTO \"public\".\"users\" (\"na\"\"me\") VALUES ('x''y') RETURNING \"id\""
        );
        assert!(key.is_none());
        let (sql, key) = insert(Engine::Mysql, &NewRow::new());
        assert_eq!(sql, "INSERT INTO `public`.`users` () VALUES ()");
        assert_eq!(key.unwrap(), "SELECT nullif(LAST_INSERT_ID(), 0)");
        let (sql, key) = insert(Engine::Sqlite, &NewRow::new());
        assert_eq!(sql, "INSERT INTO \"users\" DEFAULT VALUES");
        assert_eq!(key.unwrap(), "SELECT last_insert_rowid()");
        let sort = Sort { column: "id".into(), descending: true };
        let after = rows_after(Engine::Mysql, &table(Engine::Mysql), Some(&sort), "7");
        assert_eq!(after.unwrap(), "SELECT count(*) FROM `public`.`users` WHERE `id` < 7");
        let sort = Sort { column: "na\"me".into(), descending: true };
        assert!(rows_after(Engine::Mysql, &table(Engine::Mysql), Some(&sort), "7").is_none());

        let label = |default: Option<&str>, nullable, auto| {
            let column = table(Engine::Postgres).columns[1].clone();
            unset_label(&Column { default: default.map(str::to_string), nullable, auto, ..column })
        };
        assert_eq!(label(Some("nextval('a')"), false, true), "auto");
        assert_eq!(label(Some("'new'::text"), false, false), "new");
        assert_eq!(label(Some("'a'::text || 'b'::text"), false, false), "'a'::text || 'b'::text");
        assert_eq!(label(Some("now()"), true, false), "now()");
        assert_eq!((label(None, true, false), label(None, false, false)), ("NULL".into(), "required".into()));
    }

    #[test]
    fn checks_new_values() {
        let column = |type_name: &str, nullable| Column {
            type_name: type_name.into(),
            kind: Kind::from_type_name(type_name),
            nullable,
            ..table(Engine::Sqlite).columns[1].clone()
        };
        let ok = |engine, type_name, value| check_value(engine, &column(type_name, true), value).is_ok();
        assert!(ok(Engine::Postgres, "text", None));
        assert!(check_value(Engine::Postgres, &column("text", false), None).is_err());
        assert!(ok(Engine::Sqlite, "int", Some("-1.5e3")) && !ok(Engine::Sqlite, "int", Some("12a")));
        assert!(ok(Engine::Postgres, "int", Some(" 7")) && !ok(Engine::Postgres, "int", Some("abc")));
        // Values that the server would change in silence.
        for (engine, type_name, value) in [
            (Engine::Mysql, "int", "1.5"),
            (Engine::Mysql, "bit(8)", "b"),
            (Engine::Sqlite, "real", "inf"),
            (Engine::Sqlite, "int", "nan"),
            (Engine::Sqlite, "int", "9223372036854775808"),
        ] {
            assert!(!ok(engine, type_name, Some(value)), "{engine:?} {type_name} {value}");
        }
        assert!(ok(Engine::Mysql, "int", Some("2.0")) && ok(Engine::Mysql, "bit(8)", Some("7")));
        assert!(ok(Engine::Mysql, "bigint unsigned", Some("18446744073709551615")));
        assert!(ok(Engine::Sqlite, "int", Some("-9223372036854775808")));
        assert!(ok(Engine::Mysql, "blob", Some("0x")) && !ok(Engine::Mysql, "blob", Some("0x123")));
        let new = |type_name, value| new_value(Engine::Sqlite, &column(type_name, true), Some(value), false);
        assert_eq!(new("text", "0x1"), "'0x1'");
        assert_eq!(new("int", "5"), "'5'");
        assert!(new("", "5").ends_with("ELSE 5 END"));
        assert_eq!(new("", "007"), "'007'");
        assert!(new("blob", "0xff").ends_with("ELSE x'ff' END"));
        assert_eq!(enum_values("enum('a','it''s','b,c','')"), ["a", "it's", "b,c", ""]);
        assert!(enum_values("text").is_empty());
    }

    #[test]
    fn suggests_while_filtering() {
        let suggest = |engine, text: &str, all| {
            let mut table = table(engine);
            for name in ["paid", "Total", "order", "größe"] {
                table.columns.push(Column { name: name.into(), ..table.columns[1].clone() });
            }
            let cursor = text.find('|').unwrap();
            let text = text.replace('|', "");
            let (range, found) = super::suggest(engine, &table, &text, cursor, all);
            let found: Vec<_> = found.into_iter().map(|s| s.insert).collect();
            (text[range].to_string(), found.join(" "))
        };
        let pg = |text: &str| suggest(Engine::Postgres, text, false).1;
        assert_eq!(pg("i|"), "id paid");
        assert_eq!(pg("ID|"), "id paid");
        assert_eq!(pg("pai|"), "paid");
        assert_eq!(pg("paid|"), "");
        assert_eq!(pg("tot|"), "\"Total\"");
        assert_eq!(pg("\"tot|"), "\"Total\"");
        assert_eq!(pg("\"Total\"|"), "");
        assert_eq!(pg("ord|"), "\"order\"");
        assert_eq!(pg("grö|"), "\"größe\"");
        assert_eq!(pg("id = 5 and pa|"), "paid");
        assert_eq!(pg("lower(pa|)"), "paid");
        assert_eq!(pg("id>pa|"), "paid");
        // Operators where one has to follow.
        assert_eq!(pg("id = 5 a|"), "and");
        assert_eq!(pg("id = 5 A|"), "AND");
        assert_eq!(pg("id is n|"), "null not null");
        assert_eq!(pg("paid il|"), "ilike");
        assert_eq!(suggest(Engine::Mysql, "paid il|", false).1, "");
        // Not in values, nor before anything is typed.
        for text in ["|", "id |", "id = |", "id = 'pa|", "id = 'pa|'", "id = 5|", "new yo|", "-- i|"] {
            assert_eq!(pg(text), "", "{text}");
        }
        assert!(suggest(Engine::Postgres, "|", true).1.starts_with("id "));
        assert!(suggest(Engine::Postgres, "id |", true).1.starts_with("= <> "));
        assert_eq!(suggest(Engine::Postgres, "id = 'a|", true).1, "");
        assert_eq!(suggest(Engine::Sqlite, "tot|", false).1, "Total");
        assert_eq!(suggest(Engine::Mysql, "`or|", false).1, "`order`");
        assert_eq!(suggest(Engine::Mysql, "\"or|", false).1, "");
        // The whole word is replaced.
        assert_eq!(suggest(Engine::Postgres, "id = 1 and pa|x > 2", false).0, "pax");
    }

    fn parts(engine: Engine, text: &str) -> Vec<&str> {
        split(engine, text).into_iter().map(|r| &text[r]).collect()
    }

    #[test]
    fn splits_statements() {
        assert_eq!(parts(Engine::Sqlite, "select 1; select 2 ;\n"), ["select 1", "select 2"]);
        assert_eq!(parts(Engine::Sqlite, "-- a;b\n;;"), [] as [&str; 0]);
        assert_eq!(
            parts(Engine::Postgres, "select ';' as \"a;b\" /* ; /* ; */ */; select 2"),
            ["select ';' as \"a;b\"", "select 2"]
        );
        assert_eq!(parts(Engine::Postgres, "select 'it''s;'; x"), ["select 'it''s;'", "x"]);
        assert_eq!(parts(Engine::Mysql, r"select 'a\';b'; x"), [r"select 'a\';b'", "x"]);
        assert_eq!(parts(Engine::Postgres, r"select 'a\'; x"), [r"select 'a\'", "x"]);
        assert_eq!(parts(Engine::Postgres, "do $x$ a; b $$ c; $x$; y"), ["do $x$ a; b $$ c; $x$", "y"]);
        assert_eq!(parts(Engine::Postgres, "select $1; y"), ["select $1", "y"]);
    }

    #[test]
    fn keeps_bodies_together() {
        let trigger = "CREATE TRIGGER t AFTER INSERT ON a BEGIN \
                       UPDATE a SET x = CASE WHEN 1 THEN 2 END; DELETE FROM b; END";
        assert_eq!(parts(Engine::Sqlite, &format!("{trigger}; select 1")), [trigger, "select 1"]);
        let procedure = "CREATE PROCEDURE p() BEGIN IF 1 THEN SELECT 1; END IF; SELECT 2; END";
        assert_eq!(parts(Engine::Mysql, &format!("{procedure}; select 1")), [procedure, "select 1"]);
        assert_eq!(parts(Engine::Postgres, "BEGIN; select 1; END;"), ["BEGIN", "select 1", "END"]);
        for (engine, statement) in [
            (Engine::Mysql, "CREATE TRIGGER t BEFORE INSERT ON a FOR EACH ROW IF NEW.x THEN SET @a = 1; END IF"),
            (Engine::Mysql, "CREATE PROCEDURE p() l: LOOP IF 1 THEN LEAVE l; END IF; END LOOP l"),
            (Engine::Mysql, "CREATE PROCEDURE IF NOT EXISTS p() SELECT IF(1, 2, 3)"),
            (Engine::Mysql, "CREATE PROCEDURE p() BEGIN SELECT CASE WHEN 1 THEN IF(1, 2, 3) ELSE 4 END; \
                             CASE a WHEN 1 THEN IF b THEN SELECT 1; END IF; END CASE; SELECT 2; END"),
            (Engine::Mysql, "CREATE PROCEDURE p() BEGIN DECLARE EXIT HANDLER FOR SQLEXCEPTION BEGIN \
                             ROLLBACK; END; WHILE a DO SELECT 1; END WHILE; REPEAT SELECT REPEAT('a', 2); \
                             UNTIL 1 END REPEAT; SELECT 1; END"),
            (Engine::Mysql, "CREATE FUNCTION f() RETURNS INT RETURN CASE WHEN 1 THEN 2 END"),
            (Engine::Mysql, "CREATE TRIGGER t BEFORE INSERT ON a FOR EACH ROW BEGIN SET NEW.end = 1; END"),
            (Engine::Postgres, "CREATE FUNCTION f() RETURNS int BEGIN ATOMIC SELECT 1; SELECT 2; END"),
            (Engine::Postgres, "CREATE RULE r AS ON INSERT TO a DO ALSO (DELETE FROM b; DELETE FROM c)"),
            (Engine::Sqlite, "CREATE TABLE event (function text, begin date)"),
        ] {
            assert_eq!(parts(engine, &format!("{statement}; select 1")), [statement, "select 1"]);
        }
    }

    #[test]
    fn follows_the_rules_of_each_engine() {
        assert_eq!(parts(Engine::Mysql, "select 5--1; x"), ["select 5--1", "x"]);
        assert_eq!(parts(Engine::Mysql, "select 5 -- 1; x"), ["select 5"]);
        assert_eq!(parts(Engine::Postgres, "select 5--1; x"), ["select 5"]);
        assert_eq!(parts(Engine::Mysql, "/*!40101 SET a = 1 */; x"), ["/*!40101 SET a = 1 */", "x"]);
        assert_eq!(parts(Engine::Sqlite, "select [it's; a]; x"), ["select [it's; a]", "x"]);
        assert_eq!(parts(Engine::Postgres, "select a[1]; x"), ["select a[1]", "x"]);
    }

    #[test]
    fn knows_delimiters() {
        let text = "select 0;\nDELIMITER $$\nCREATE PROCEDURE p()\nBEGIN\n  DELETE FROM a; -- $$\n  \
                    SELECT '$$';\nEND$$\n\ndelimiter ;\nselect 1; select 2";
        let procedure = "CREATE PROCEDURE p()\nBEGIN\n  DELETE FROM a; -- $$\n  SELECT '$$';\nEND";
        assert_eq!(parts(Engine::Mysql, text), ["select 0", procedure, "select 1", "select 2"]);
        assert_eq!(parts(Engine::Mysql, "delimiter //\na; b//\nc //"), ["a; b", "c"]);
        assert_eq!(parts(Engine::Mysql, "delimiter ;;\na; b;;\nc"), ["a; b", "c"]);
        assert_eq!(parts(Engine::Mysql, "delimiter"), [] as [&str; 0]);
    }

    #[test]
    fn finds_statement_at_cursor() {
        let text = "select 1;\n\nselect 2;\n";
        let at = |cursor| statement_at(Engine::Sqlite, text, cursor).map(|r| &text[r]);
        assert_eq!(at(0), Some("select 1"));
        assert_eq!(at(9), Some("select 1"));
        assert_eq!(at(12), Some("select 2"));
        assert_eq!(at(text.len()), Some("select 2"));
        assert_eq!(statement_at(Engine::Sqlite, "", 0), None);

        // `|` is the cursor.
        for (text, expected) in [
            ("delete from a;\n  |  select 1;", "select 1"),
            ("delete from a;\n-- all| of\n-- them\nselect 1;", "select 1"),
            ("delete from a;\n-- note|\n\nselect 1;", "delete from a"),
            ("delete from a;\n|\nselect 1;", "delete from a"),
            ("delete from a; | -- note\nselect 1;", "delete from a"),
            ("| \n\nselect 1;", "select 1"),
        ] {
            let cursor = text.find('|').unwrap();
            let text = text.replace('|', "");
            let found = statement_at(Engine::Sqlite, &text, cursor).unwrap();
            assert_eq!(&text[found], expected, "{text}");
        }
    }

    #[test]
    fn recognizes_statements() {
        assert!(returns_rows("/* hi */ select 1"));
        assert!(returns_rows("insert into a values (1) returning id"));
        assert!(!returns_rows("insert into a values ('returning')"));
        assert_eq!(transaction_effect("begin"), Some(true));
        for (sql, effect) in [
            ("start transaction read only", Some(true)),
            ("commit", Some(false)),
            ("end transaction", Some(false)),
            ("commit and chain", Some(true)),
            ("rollback work and no chain", Some(false)),
            ("rollback to savepoint a", None),
            ("rollback transaction to savepoint a", None),
            ("commit prepared 'a'", None),
            ("prepare transaction 'a'", Some(false)),
            ("prepare a as select 1", None),
        ] {
            assert_eq!(transaction_effect(sql), effect, "{sql}");
        }
        assert!(commits("end") && commits("commit and chain") && !commits("rollback"));
        assert!(changes_session("create temp table a (b int)") && !changes_session("create table a (b int)"));
        assert!(copies_through_client("copy a (b) from stdin with (format csv)"));
        assert!(!copies_through_client("copy stdin from '/tmp/a'"));
        assert_eq!(summary("delete from a", 1), "1 row deleted");
    }

    #[test]
    fn knows_what_only_reads() {
        for sql in [
            "select replace(name, 'a', 'b') from t -- delete",
            "WITH a AS (SELECT 1) SELECT * FROM a",
            "explain select 'insert into'",
            "show tables",
            "select \"update\" from t",
            "select count(*) filter (where a in (1, 2)), sum(b) over (order by c) from t",
            "select coalesce(max(a), 0)::numeric(10, 2) from t where exists (select 1)",
        ] {
            assert!(only_reads(Engine::Postgres, sql), "{sql}");
        }
        for sql in [
            "delete from t",
            "with a as (delete from t returning *) select * from a",
            "explain analyze update t set a = 1",
            "select * into b from a",
            "insert into t (a) values (1)",
            "with a as (select 1) insert into t(a) select * from a",
            "pragma user_version = 3",
            "drop table t",
            "call p()",
            "",
            "select setval('s', 1)",
            "select delete_everything ()",
            "select public.count(1)",
            "select \"f\"()",
            "values (nextval('s'))",
            "explain analyze execute p",
            "explain analyze refresh materialized view v",
        ] {
            assert!(!only_reads(Engine::Postgres, sql), "{sql}");
        }
        for sql in ["with a as (select 1) update (t) set b = 1", "select 1 /*! into outfile 'a' */"] {
            assert!(!only_reads(Engine::Mysql, sql), "{sql}");
        }
        assert!(is_harmless("yearweek") && is_harmless("any_value") && is_harmless("json_type"));
    }
}
