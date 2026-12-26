//! Suggestions for the SQL editor.
//!
//! The statement around the cursor is only split into tokens, never fully
//! parsed: it is unfinished most of the time. What can't be made sense of
//! falls back to keywords.

use super::{
    Engine, Schema, Table,
    sql::{self, Lexer, Token},
};
use std::{collections::HashMap, ops::Range};

/// More than anyone scrolls through, but all columns of most tables.
const MAX_ITEMS: usize = 200;

/// Statements with more brackets inside each other get no suggestions.
const MAX_DEPTH: i32 = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ItemKind {
    Column,
    Table,
    Schema,
    Keyword,
    Function,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub label: String,
    pub insert: String,
    /// The type of a column, or where something is from.
    pub detail: String,
    pub kind: ItemKind,
}

const START: &[&str] = &[
    "SELECT", "INSERT INTO", "UPDATE", "DELETE FROM", "WITH", "CREATE TABLE", "CREATE INDEX",
    "CREATE UNIQUE INDEX", "CREATE VIEW", "ALTER TABLE", "DROP TABLE", "DROP VIEW", "DROP INDEX",
    "EXPLAIN", "BEGIN", "COMMIT", "ROLLBACK",
];
/// Where a value can be.
const VALUE: &[&str] = &[
    "DISTINCT", "CASE", "NOT", "NULL", "TRUE", "FALSE", "EXISTS", "SELECT", "ALL", "ANY",
    "DEFAULT", "INTERVAL", "CURRENT_DATE", "CURRENT_TIMESTAMP",
];
/// After a value or the name of a table.
const AFTER: &[&str] = &[
    "FROM", "WHERE", "AND", "OR", "AS", "JOIN", "LEFT JOIN", "INNER JOIN", "RIGHT JOIN",
    "FULL JOIN", "CROSS JOIN", "ON", "USING", "GROUP BY", "ORDER BY", "HAVING", "LIMIT", "OFFSET",
    "ASC", "DESC", "NULLS FIRST", "NULLS LAST", "LIKE", "ILIKE", "IN", "BETWEEN", "IS NULL",
    "IS NOT NULL", "NOT LIKE", "NOT IN", "NOT NULL", "UNION", "UNION ALL", "INTERSECT", "EXCEPT", "SET", "VALUES",
    "RETURNING", "WHEN", "THEN", "ELSE", "END", "OVER", "PARTITION BY", "DEFAULT", "PRIMARY KEY",
    "UNIQUE", "REFERENCES", "ADD COLUMN", "DROP COLUMN", "RENAME COLUMN", "RENAME TO",
    "ON CONFLICT", "ON DUPLICATE KEY UPDATE",
];
/// Words that are followed by a value or a column.
const OPENING: &[&str] = &[
    "ALL", "AND", "ANY", "BETWEEN", "BY", "CASE", "COLUMN", "DISTINCT", "DIV", "ELSE", "ESCAPE",
    "EXISTS", "GLOB", "HAVING", "ILIKE", "IN", "LIKE", "MOD", "NOT", "ON", "OR", "REGEXP",
    "RETURNING", "RLIKE", "SELECT", "SET", "SOME", "THEN", "TO", "USING", "VALUES", "WHEN", "WHERE",
];
/// Words that end the list of tables after `FROM`.
const CLAUSES: &[&str] = &[
    "EXCEPT", "FETCH", "FOR", "GROUP", "HAVING", "INTERSECT", "LIMIT", "OFFSET", "ON", "ORDER",
    "RETURNING", "SELECT", "SET", "UNION", "USING", "VALUES", "WHERE", "WINDOW",
];
const SET_OPERATIONS: &[&str] = &["UNION", "INTERSECT", "EXCEPT"];

pub(super) fn functions(engine: Engine) -> impl Iterator<Item = &'static str> {
    const COMMON: &[&str] = &[
        "count", "sum", "avg", "min", "max", "coalesce", "nullif", "lower", "upper", "length",
        "trim", "replace", "round", "abs", "cast", "row_number", "rank", "dense_rank", "lag",
        "lead", "first_value", "last_value",
    ];
    let own: &[&str] = match engine {
        Engine::Postgres => &[
            "now", "date_trunc", "date_part", "extract", "age", "to_char", "to_date",
            "to_timestamp", "string_agg", "array_agg", "json_agg", "jsonb_agg",
            "json_build_object", "jsonb_build_object", "unnest", "concat", "substring", "position",
            "split_part", "regexp_replace", "greatest", "least", "ceil", "floor", "random",
            "generate_series", "gen_random_uuid",
        ],
        Engine::Mysql => &[
            "now", "curdate", "date", "date_format", "date_add", "date_sub", "datediff", "year",
            "month", "day", "unix_timestamp", "from_unixtime", "group_concat", "concat",
            "concat_ws", "substring", "ifnull", "if", "greatest", "least", "ceil", "floor", "rand",
            "json_extract", "json_object", "last_insert_id", "uuid",
        ],
        Engine::Sqlite => &[
            "date", "time", "datetime", "strftime", "julianday", "unixepoch", "group_concat",
            "substr", "instr", "ifnull", "iif", "printf", "random", "typeof", "total", "hex",
            "json_extract", "json_object", "json_each", "last_insert_rowid", "changes",
        ],
    };
    COMMON.iter().chain(own).copied()
}

#[derive(Clone, Copy)]
struct Part<'a> {
    token: Token,
    text: &'a str,
}

impl<'a> Part<'a> {
    /// Whether this is one of the keywords, which are in upper case.
    fn is(&self, words: &[&str]) -> bool {
        self.token == Token::Word && words.iter().any(|w| self.text.eq_ignore_ascii_case(w))
    }

    fn quoted_name(&self, engine: Engine) -> Option<String> {
        let quote = self.text.chars().next().filter(|c| *c == '`' || *c == '"')?;
        let quotes_names = if engine == Engine::Mysql { quote == '`' } else { true };
        let inner = self.text[1..].strip_suffix(quote).unwrap_or(&self.text[1..]);
        (quotes_names && self.text.len() > 1).then(|| inner.to_string())
    }

    fn is_number(&self) -> bool {
        self.token == Token::Word && self.text.starts_with(|c: char| c.is_ascii_digit())
    }

    /// The name of something, unless this is a keyword.
    fn name(&self, engine: Engine) -> Option<String> {
        if self.token == Token::Word {
            let keyword = sql::is_reserved(&self.text.to_ascii_lowercase());
            (!keyword && !self.is_number()).then(|| self.text.to_string())
        } else {
            self.quoted_name(engine)
        }
    }

    /// One of the few keywords that end a value, or any other end of one.
    fn ends_value(&self, engine: Engine) -> bool {
        match self.token {
            Token::Word => {
                self.is(&["NULL", "TRUE", "FALSE", "END", "DEFAULT"])
                    || self.is_number()
                    || self.name(engine).is_some() && !self.is(OPENING)
            }
            _ => self.text == ")" || self.text.len() > 1,
        }
    }
}

/// Something with columns in a `FROM` clause.
#[derive(Clone, Default)]
struct Relation {
    /// What the statement calls it.
    name: String,
    /// Names and types.
    columns: Vec<(String, String)>,
}

struct Context<'a> {
    engine: Engine,
    schema: &'a Schema,
    parts: Vec<Part<'a>>,
}

impl<'a> Context<'a> {
    fn text(&self, ix: usize) -> &'a str {
        self.parts.get(ix).map_or("", |part| part.text)
    }

    /// Where the bracket that opens at `open` closes, or else the end.
    fn close(&self, open: usize, end: usize) -> usize {
        let mut depth = 0;
        for ix in open..end {
            match self.text(ix) {
                "(" => depth += 1,
                ")" => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                return ix;
            }
        }
        end
    }

    /// The parts of `block` that are not in brackets, by their position.
    /// Brackets themselves are included.
    fn outer(&self, block: Range<usize>) -> Vec<usize> {
        let mut out = Vec::new();
        let mut ix = block.start;
        while ix < block.end {
            out.push(ix);
            if self.text(ix) == "(" {
                ix = self.close(ix, block.end);
                if ix < block.end {
                    out.push(ix);
                }
            }
            ix += 1;
        }
        out
    }

    /// The blocks around `at`: the innermost brackets first, then what those
    /// are in. Queries joined by `UNION` are blocks of their own.
    fn blocks(&self, at: usize) -> Vec<Range<usize>> {
        let mut open = Vec::new();
        for ix in 0..at {
            match self.text(ix) {
                "(" => open.push(ix),
                ")" => drop(open.pop()),
                _ => {}
            }
        }
        let around = |start: usize, end: usize| {
            let mut block = start..end;
            for ix in self.outer(start..end) {
                if self.parts[ix].is(SET_OPERATIONS) {
                    if ix < at {
                        block.start = ix + 1;
                    } else {
                        block.end = ix;
                        break;
                    }
                }
            }
            block
        };
        let total = self.parts.len();
        let brackets = open.iter().rev().map(|open| around(open + 1, self.close(*open, total)));
        brackets.chain([around(0, total)]).collect()
    }

    /// The table with this name, which can have a schema in front.
    fn table(&self, path: &[String]) -> Option<&'a Table> {
        let (name, rest) = path.split_last()?;
        let tables = self.schema.tables.iter().filter(|t| t.name.eq_ignore_ascii_case(name));
        match rest.last() {
            Some(schema) => tables
                .into_iter()
                .find(|t| t.schema.as_ref().is_none_or(|s| s.eq_ignore_ascii_case(schema))),
            None => tables.min_by_key(|t| t.schema.as_deref().is_some_and(|s| s != "public")),
        }
        .map(|table| &**table)
    }

    fn table_columns(table: &Table) -> Vec<(String, String)> {
        table.columns.iter().map(|c| (c.name.clone(), c.type_name.clone())).collect()
    }

    /// Reads `schema.table` at `ix`, and where that ends.
    fn path(&self, mut ix: usize, end: usize) -> (Vec<String>, usize) {
        let mut path = Vec::new();
        while ix < end && let Some(name) = self.parts[ix].name(self.engine) {
            path.push(name);
            ix += 1;
            if ix >= end || self.text(ix) != "." {
                break;
            }
            ix += 1;
        }
        (path, ix)
    }

    /// The names that `WITH` gives to queries in this block.
    fn with(&self, block: Range<usize>, known: &mut Vec<Relation>) {
        let outer = self.outer(block.clone());
        let Some(with) = outer.iter().position(|ix| self.parts[*ix].is(&["WITH"])) else { return };
        let mut ix = outer[with] + 1;
        if ix < block.end && self.parts[ix].is(&["RECURSIVE"]) {
            ix += 1;
        }
        while ix < block.end {
            let Some(name) = self.parts[ix].name(self.engine) else { return };
            ix += 1;
            let mut names = Vec::new();
            if self.text(ix) == "(" {
                let close = self.close(ix, block.end);
                let listed = (ix + 1..close).filter_map(|ix| self.parts[ix].name(self.engine));
                names = listed.collect();
                ix = close + 1;
            }
            while ix < block.end && self.parts[ix].is(&["AS", "NOT", "MATERIALIZED"]) {
                ix += 1;
            }
            if self.text(ix) != "(" {
                return;
            }
            let close = self.close(ix, block.end);
            let mut columns = self.results(ix + 1..close, known);
            if !names.is_empty() {
                let mut types = columns.into_iter().map(|(_, type_name)| type_name);
                columns =
                    names.into_iter().map(|name| (name, types.next().unwrap_or_default())).collect();
            }
            known.push(Relation { name, columns });
            if self.text(close + 1) != "," {
                return;
            }
            ix = close + 2;
        }
    }

    /// The columns that a query returns, as far as they have a clear name.
    fn results(&self, block: Range<usize>, known: &[Relation]) -> Vec<(String, String)> {
        let mut known = known.to_vec();
        self.with(block.clone(), &mut known);
        let outer = self.outer(block.clone());
        let is = |ix: &usize, words: &[&str]| self.parts[*ix].is(words);
        let Some(select) = outer.iter().position(|ix| is(ix, &["SELECT"])) else {
            return Vec::new();
        };
        let list = &outer[select + 1..];
        let first_end = list.iter().position(|ix| is(ix, SET_OPERATIONS)).unwrap_or(list.len());
        let query = outer[select]..list.get(first_end).copied().unwrap_or(block.end);
        let relations = self.relations(query, &known);
        let end = list.iter().position(|ix| is(ix, CLAUSES) || is(ix, &["FROM"]));
        let mut out = Vec::new();
        for item in list[..end.unwrap_or(list.len())].split(|ix| self.text(*ix) == ",") {
            let Some((&last, before)) = item.split_last() else { continue };
            let previous = before.last().map(|ix| self.parts[*ix]);
            let after_dot = previous.is_some_and(|part| part.text == ".");
            let owner = after_dot
                .then(|| before.iter().rev().nth(1))
                .flatten()
                .and_then(|ix| self.parts[*ix].name(self.engine));
            let from = |relation: &&Relation| {
                owner.as_ref().is_none_or(|owner| relation.name.eq_ignore_ascii_case(owner))
            };
            if self.text(last) == "*" {
                out.extend(relations.iter().filter(from).flat_map(|r| r.columns.clone()));
                continue;
            }
            let Some(name) = self.parts[last].name(self.engine) else { continue };
            // A column, or a new name for some value.
            let plain = previous.is_none() || after_dot;
            if !plain && !previous.is_some_and(|p| p.is(&["AS", "DISTINCT"]) || p.ends_value(self.engine)) {
                continue;
            }
            let columns = relations.iter().filter(from).flat_map(|r| &r.columns);
            let known = columns.into_iter().find(|c| plain && c.0.eq_ignore_ascii_case(&name));
            out.push((name, known.map(|c| c.1.clone()).unwrap_or_default()));
        }
        out
    }

    /// What the query in this block reads from or writes to.
    fn relations(&self, block: Range<usize>, known: &[Relation]) -> Vec<Relation> {
        let creates = self.parts.first().is_some_and(|part| part.is(&["CREATE"]));
        let mut out = Vec::new();
        let (mut expected, mut in_from) = (false, false);
        let mut ix = block.start;
        while ix < block.end {
            let part = self.parts[ix];
            if part.text == "," {
                expected = in_from;
            } else if part.text == "(" {
                let close = self.close(ix, block.end);
                if expected && self.parts.get(ix + 1).is_some_and(|p| p.is(&["SELECT", "WITH"])) {
                    let columns = self.results(ix + 1..close, known);
                    let (name, end) = self.alias(close + 1, block.end);
                    out.push(Relation { name: name.unwrap_or_default(), columns });
                    expected = false;
                    ix = end;
                    continue;
                }
                ix = close;
            } else if self.names_table(ix, creates) {
                expected = true;
                in_from = part.is(&["FROM", "JOIN"]);
            } else if part.is(CLAUSES) {
                (expected, in_from) = (false, false);
            } else if expected && !part.is(&["ONLY", "LATERAL", "IF", "EXISTS"]) {
                let (path, mut end) = self.path(ix, block.end);
                expected = false;
                if let Some(name) = path.last() {
                    if self.text(end) == "(" && in_from {
                        end = self.close(end, block.end) + 1;
                    }
                    let known = known.iter().rev().find(|r| r.name.eq_ignore_ascii_case(name));
                    let columns = match known.filter(|_| path.len() == 1) {
                        Some(known) => known.columns.clone(),
                        None => self.table(&path).map(Self::table_columns).unwrap_or_default(),
                    };
                    let (alias, end) = self.alias(end, block.end);
                    out.push(Relation { name: alias.unwrap_or(name.clone()), columns });
                    ix = end;
                    continue;
                }
            }
            ix += 1;
        }
        out
    }

    /// Whether the part at `ix` is followed by a table.
    fn names_table(&self, ix: usize, creates: bool) -> bool {
        let before = |words: &[&str]| ix > 0 && self.parts[ix - 1].is(words);
        let part = self.parts[ix];
        part.is(&["JOIN", "INTO", "REFERENCES", "TRUNCATE"])
            || part.is(&["FROM"]) && !before(&["DISTINCT"])
            || part.is(&["UPDATE"]) && !before(&["DO", "KEY", "FOR", "ON"])
            || part.is(&["TABLE"]) && !creates
            || part.is(&["ON"]) && creates && !self.parts.iter().any(|p| p.is(&["SELECT"]))
    }

    fn alias(&self, mut ix: usize, end: usize) -> (Option<String>, usize) {
        let explicit = ix < end && self.parts[ix].is(&["AS"]);
        if explicit {
            ix += 1;
        }
        let name = self
            .parts
            .get(ix)
            .filter(|part| ix < end && !part.is(CLAUSES) && !part.is(&["TABLESAMPLE", "CONFLICT"]))
            .and_then(|part| part.name(self.engine));
        let end = ix + usize::from(name.is_some());
        (name, end)
    }
}

/// What can be at the cursor.
enum Place {
    /// The name of a table.
    Table,
    /// A value, such as a column.
    Value,
    /// Only these keywords. Such a word may also be a new name, unless `sure`.
    Keywords { words: &'static [&'static str], sure: bool },
    Nothing,
}

/// Finds out what comes after the first `at` parts.
fn place(context: &Context, at: usize, block: &Range<usize>) -> Place {
    let parts = &context.parts;
    let sure = |words| Place::Keywords { words, sure: true };
    let Some(last) = at.checked_sub(1) else { return sure(START) };
    let part = parts[last];
    let first = |words: &[&str]| parts[0].is(words);
    let before = |words: &[&str]| last > 0 && parts[last - 1].is(words);
    let creates = first(&["CREATE"]);

    if part.is(&["EXPLAIN", "ANALYZE"]) {
        return sure(START);
    }
    if part.is(&["AS"]) {
        // Otherwise a new name follows.
        return if creates { sure(&["SELECT", "WITH"]) } else { Place::Nothing };
    }
    let pairs: [(&[&str], &[&str]); 10] = [
        (&["GROUP", "ORDER", "PARTITION"], &["BY"]),
        (&["INSERT"], &["INTO"]),
        (&["DELETE"], &["FROM"]),
        (&["LEFT", "RIGHT", "FULL"], &["JOIN", "OUTER JOIN"]),
        (&["INNER", "CROSS", "OUTER", "NATURAL"], &["JOIN"]),
        (&["IS"], &["NULL", "NOT NULL", "TRUE", "FALSE", "DISTINCT FROM"]),
        (&["UNION", "INTERSECT", "EXCEPT"], &["ALL", "SELECT"]),
        (&["CREATE"], &["TABLE", "INDEX", "UNIQUE INDEX", "VIEW", "TRIGGER", "FUNCTION", "SCHEMA"]),
        (&["DROP", "ALTER"], &["TABLE", "VIEW", "INDEX", "COLUMN", "SCHEMA", "IF EXISTS"]),
        (&["PRIMARY", "FOREIGN"], &["KEY"]),
    ];
    if let Some((_, next)) = pairs.iter().find(|(words, _)| part.is(words)) {
        return sure(next);
    }
    if context.names_table(last, creates) {
        // `extract(year FROM created_at)`
        let function = block.start.checked_sub(2).filter(|_| part.is(&["FROM"]));
        let takes_from = ["EXTRACT", "SUBSTRING", "TRIM", "OVERLAY", "POSITION"];
        let is_value = function.is_some_and(|ix| parts[ix].is(&takes_from));
        return if is_value { Place::Value } else { Place::Table };
    }
    if part.is(&["ONLY", "LATERAL"]) || part.is(&["EXISTS"]) && before(&["IF"]) {
        return if creates { Place::Nothing } else { Place::Table };
    }
    // Something new is being named.
    if creates && part.is(&["TABLE", "VIEW", "INDEX"]) || part.is(&["COLUMN"]) && before(&["ADD"]) {
        return Place::Nothing;
    }
    if part.text == "," || part.text == "(" {
        let defines = creates && !parts[..at].iter().any(|p| p.is(&["SELECT", "ON"]));
        if defines {
            return Place::Nothing;
        }
    }
    if part.text == "," {
        // Between tables, or between values?
        let mut in_from = false;
        for ix in context.outer(block.start..last) {
            if context.names_table(ix, creates) {
                in_from = true;
            } else if parts[ix].is(CLAUSES) {
                in_from = false;
            }
        }
        return if in_from { Place::Table } else { Place::Value };
    }
    // The type of `value::type`.
    if part.text == ":" {
        return Place::Nothing;
    }
    let is_star = part.text == "*"
        && last > 0
        && (parts[last - 1].is(&["SELECT", "DISTINCT", "ALL"])
            || [",", ".", "("].contains(&parts[last - 1].text));
    if part.is(OPENING) || !is_star && !part.ends_value(context.engine) {
        return Place::Value;
    }
    Place::Keywords { words: AFTER, sure: false }
}

/// How well a name fits what was typed; less is better.
fn rank(name: &str, typed: &str) -> Option<u8> {
    let name = name.to_lowercase();
    let at = name.find(typed)?;
    Some(match at {
        0 if name.len() == typed.len() => 0,
        0 => 1,
        _ if name.contains(&format!("_{typed}")) => 2,
        // A single letter is somewhere in most names.
        _ if typed.len() == 1 => return None,
        _ => 3,
    })
}

struct Found {
    typed: String,
    items: Vec<((bool, u8, u8), Item)>,
}

impl Found {
    /// Adds an item if it fits. What starts with the typed text comes first,
    /// then the smaller `group`.
    fn add(&mut self, group: u8, name: &str, item: impl FnOnce() -> Item) {
        if let Some(rank) = rank(name, &self.typed) {
            self.items.push(((rank > 1, group, rank), item()));
        }
    }
}

/// Suggestions for the word that ends at `cursor`, and the range they
/// replace. Unless asked for `all`, there are only those that are likely
/// wanted while typing.
pub fn complete(
    engine: Engine,
    schema: &Schema,
    text: &str,
    cursor: usize,
    all: bool,
) -> (Range<usize>, Vec<Item>) {
    let mut range = cursor..cursor;
    // The statement around the cursor. After a semicolon starts a new one.
    let statements = sql::split(engine, text);
    let after = statements.partition_point(|s| s.start < cursor);
    let mut start = after.checked_sub(1).map_or(0, |ix| statements[ix].start);
    let mut end = after.checked_sub(1).map_or(0, |ix| statements[ix].end).max(cursor);
    let mut lexer = Lexer { text: &text[..cursor], pos: start, engine };
    let mut tokens: Vec<_> = lexer.by_ref().collect();
    if let Some(semicolon) = tokens.iter().rposition(|(token, _)| *token == Token::Semicolon)
        && statements.get(after.wrapping_sub(1)).is_some_and(|s| s.end <= tokens[semicolon].1.start)
    {
        start = tokens[semicolon].1.end;
        end = cursor;
        tokens.drain(..=semicolon);
    }

    // The word at the cursor.
    let mut typed = "";
    if let Some((token, last)) = tokens.last().cloned()
        && last.end == cursor
    {
        let part = Part { token, text: &text[last.clone()] };
        let opened = part.quoted_name(engine).filter(|_| {
            part.text.len() == 1 || !part.text.ends_with(['"', '`'])
        });
        let is_open_quote = part.text == "`" || part.text == "\"" && engine != Engine::Mysql;
        if token == Token::Comment {
            if !part.text.ends_with(['\n', '/']) || part.text.starts_with("--") && !part.text.ends_with('\n') {
                return (range, Vec::new());
            }
        } else if token == Token::Word && !part.is_number() {
            typed = part.text;
        } else if opened.is_some() || is_open_quote {
            typed = &part.text[1..];
        } else if token == Token::Word || part.text.len() > 1 || part.text == "'" || part.text == "\"" {
            // A number or text.
            return (range, Vec::new());
        }
        if !typed.is_empty() || is_open_quote {
            range.start = last.start;
            tokens.pop();
            let rest = &text[cursor..];
            // The other half of a pair of quotes.
            if range.start + 1 + typed.len() == cursor
                && let Some(quote) = text[range.start..].chars().next()
                && !quote.is_alphanumeric()
                && rest.starts_with(quote)
            {
                range.end += 1;
            }
        }
    }
    let quoted = !typed.is_empty() && !text[range.start..].starts_with(typed) || range.len() > typed.len();

    tokens.retain(|(token, _)| *token != Token::Comment);
    let part = |(token, range): (Token, Range<usize>)| Part { token, text: &text[range] };
    let mut parts: Vec<_> = tokens.into_iter().map(part).collect();
    // The names in front, as in `schema.table.`.
    let mut path = Vec::new();
    let has_path = parts.last().is_some_and(|part| part.text == ".");
    while parts.last().is_some_and(|part| part.text == ".") {
        parts.pop();
        let part = parts.pop().filter(|part| !part.is_number());
        let name = part.and_then(|p| p.quoted_name(engine).or(Some(p.text.to_string())));
        let Some(name) = name else { return (range, Vec::new()) };
        path.insert(0, name);
    }
    let at = parts.len();
    if end > range.end {
        let after = Lexer { text: &text[..end], pos: range.end, engine };
        parts.extend(after.filter(|(token, _)| *token != Token::Comment).map(part));
    }
    // Every level is looked into on its own, which takes time and stack.
    let depth = parts.iter().scan(0i32, |depth, part| {
        *depth += i32::from(part.text == "(") - i32::from(part.text == ")");
        Some(*depth)
    });
    if depth.max().is_some_and(|depth| depth > MAX_DEPTH) {
        return (range, Vec::new());
    }
    let context = Context { engine, schema, parts };
    let blocks = context.blocks(at);
    let place = place(&context, at, &blocks[0]);

    // Without a word there is only something to say after `FROM` or a dot.
    if typed.is_empty() && !has_path && !all && !quoted && !matches!(place, Place::Table) {
        return (range, Vec::new());
    }

    let mut known = Vec::new();
    for block in blocks.iter().rev() {
        context.with(block.clone(), &mut known);
    }
    let known = known;
    let scopes: Vec<_> = blocks.iter().map(|block| context.relations(block.clone(), &known)).collect();

    // Quotes that are typed already are replaced together with the name.
    let write = |name: &str| if quoted { sql::ident(engine, name) } else { sql::readable(engine, name) };
    let internal = |table: &Table| {
        table.schema.as_deref().is_some_and(|s| sql::is_internal_schema(engine, s))
    };
    let mut found = Found { typed: typed.to_lowercase(), items: Vec::new() };
    let column = |label: String, insert: String, detail: String| Item {
        label,
        insert,
        detail,
        kind: ItemKind::Column,
    };

    if has_path {
        let is_table = matches!(place, Place::Table);
        let relation = scopes
            .iter()
            .flatten()
            .find(|r| path.len() == 1 && !is_table && r.name.eq_ignore_ascii_case(&path[0]));
        let columns = match relation {
            Some(relation) => relation.columns.clone(),
            None if is_table => Vec::new(),
            None => context.table(&path).map(Context::table_columns).unwrap_or_default(),
        };
        for (name, type_name) in &columns {
            found.add(0, name, || column(name.clone(), write(name), type_name.clone()));
        }
        if relation.is_none() && path.len() == 1 {
            let inside = |t: &&std::sync::Arc<Table>| {
                t.schema.as_ref().is_some_and(|s| s.eq_ignore_ascii_case(&path[0]))
            };
            for table in schema.tables.iter().filter(inside) {
                found.add(1, &table.name, || Item {
                    label: table.name.clone(),
                    insert: write(&table.name),
                    detail: String::new(),
                    kind: ItemKind::Table,
                });
            }
        }
        return (range, finish(found, typed, all));
    }

    // Match the case the user types in.
    let sample = if typed.is_empty() { context.text(0) } else { typed };
    let lower = sample.contains(char::is_lowercase);
    let keyword = |word: &str| {
        let insert = if lower { word.to_lowercase() } else { word.to_string() };
        Item { label: insert.clone(), insert, detail: String::new(), kind: ItemKind::Keyword }
    };
    let add_keywords = |found: &mut Found, words: &[&str]| {
        for word in words {
            let fits = word.to_lowercase().starts_with(&found.typed);
            let elsewhere = *word == "ILIKE" && engine != Engine::Postgres
                || *word == "ON DUPLICATE KEY UPDATE" && engine != Engine::Mysql
                || *word == "ON CONFLICT" && engine == Engine::Mysql;
            if fits && !elsewhere {
                found.add(2, word, || keyword(word));
            }
        }
    };

    match place {
        Place::Nothing => return (range, Vec::new()),
        Place::Table => {
            for relation in &known {
                found.add(0, &relation.name, || Item {
                    label: relation.name.clone(),
                    insert: write(&relation.name),
                    detail: "with".into(),
                    kind: ItemKind::Table,
                });
            }
            for table in &schema.tables {
                let internal = internal(table);
                if internal && typed.len() < 2 {
                    continue;
                }
                let elsewhere = table.schema.as_deref().is_some_and(|s| s != "public");
                let group = if internal { 3 } else { elsewhere as u8 };
                found.add(group, &table.name, || Item {
                    label: table.name.clone(),
                    insert: match &table.schema {
                        // On MySQL without schemas, only the open database is shown.
                        Some(name) if elsewhere && !(engine == Engine::Mysql && schema.schemas.is_empty()) => {
                            format!("{}.{}", sql::readable(engine, name), write(&table.name))
                        }
                        _ => write(&table.name),
                    },
                    detail: table.schema.clone().unwrap_or_default(),
                    kind: ItemKind::Table,
                });
            }
            for name in schema.schemas.iter().filter(|s| !sql::is_internal_schema(engine, s)) {
                found.add(2, name, || Item {
                    label: name.clone(),
                    insert: format!("{}.", write(name)),
                    detail: "schema".into(),
                    kind: ItemKind::Schema,
                });
            }
        }
        Place::Value => {
            // `USING (id)` and `INSERT INTO t (id)` take no table in front.
            let bare = blocks[0].start.checked_sub(2).is_some_and(|ix| context.parts[ix].is(&["USING"]))
                || context.parts.first().is_some_and(|p| p.is(&["INSERT", "UPDATE"]));
            let visible: usize = scopes.iter().map(Vec::len).sum();
            for (depth, scope) in scopes.iter().enumerate() {
                let mut count: HashMap<String, usize> = HashMap::new();
                for (name, _) in scope.iter().flat_map(|r| &r.columns) {
                    *count.entry(name.to_lowercase()).or_default() += 1;
                }
                for relation in scope {
                    for (name, type_name) in &relation.columns {
                        let shared = count[&name.to_lowercase()] > 1;
                        let ambiguous = shared && !bare && !quoted;
                        found.add(depth.min(1) as u8, name, || {
                            let owner = &relation.name;
                            let detail = match (visible > 1 && !shared, type_name.as_str()) {
                                (true, "") => owner.clone(),
                                (true, type_name) => format!("{owner} · {type_name}"),
                                (false, type_name) => type_name.to_string(),
                            };
                            if ambiguous && !owner.is_empty() {
                                let insert = format!("{}.{}", write(owner), write(name));
                                column(format!("{owner}.{name}"), insert, detail)
                            } else {
                                column(name.clone(), write(name), detail)
                            }
                        });
                    }
                }
                for relation in scope.iter().filter(|r| !r.name.is_empty()) {
                    // To go on with a dot.
                    found.add(1, &relation.name, || Item {
                        label: relation.name.clone(),
                        insert: write(&relation.name),
                        detail: "table".into(),
                        kind: ItemKind::Table,
                    });
                }
            }
            // `FROM` comes later, so this can be about any table.
            let selects = context.parts[..at].iter().any(|p| p.is(&["SELECT"]));
            if visible == 0 && selects && (typed.len() > 1 || quoted) {
                let own = || schema.tables.iter().filter(|t| !internal(t));
                let mut owners: Vec<(&str, &Table, usize)> = Vec::new();
                let mut places: HashMap<&str, usize> = HashMap::new();
                for table in own() {
                    for column in &table.columns {
                        if rank(&column.name, &found.typed).is_none() {
                            continue;
                        }
                        let ix = *places.entry(&column.name).or_insert_with(|| {
                            owners.push((&column.name, table, 0));
                            owners.len() - 1
                        });
                        owners[ix].2 += 1;
                    }
                }
                for (name, table, tables) in owners {
                    found.add(0, name, || {
                        let detail = match tables {
                            1 => table.name.clone(),
                            n => format!("{n} tables"),
                        };
                        column(name.to_string(), write(name), detail)
                    });
                }
                for table in own() {
                    found.add(1, &table.name, || Item {
                        label: table.name.clone(),
                        insert: write(&table.name),
                        detail: "table".into(),
                        kind: ItemKind::Table,
                    });
                }
            }
            if !quoted {
                add_keywords(&mut found, VALUE);
                if typed.len() > 1 {
                    let open = if text[cursor..].starts_with('(') { "" } else { "(" };
                    for name in functions(engine) {
                        if !name.starts_with(&found.typed) {
                            continue;
                        }
                        let name = if lower { name.to_string() } else { name.to_uppercase() };
                        found.add(3, &name, || Item {
                            label: name.clone(),
                            insert: format!("{name}{open}"),
                            detail: "function".into(),
                            kind: ItemKind::Function,
                        });
                    }
                }
            }
        }
        // A single letter is more likely to be the short name of a table.
        Place::Keywords { sure: false, .. } if typed.len() < 2 && !all => {}
        Place::Keywords { .. } if quoted => {}
        Place::Keywords { words, .. } => add_keywords(&mut found, words),
    }
    // In doubt it can be any keyword.
    if found.items.is_empty() && typed.len() > 1 && !quoted && !matches!(place, Place::Table) {
        add_keywords(&mut found, START);
        add_keywords(&mut found, VALUE);
        add_keywords(&mut found, AFTER);
    }
    debug_assert!(start <= cursor);
    (range, finish(found, typed, all))
}

fn finish(mut found: Found, typed: &str, all: bool) -> Vec<Item> {
    // Enter is a new line again once the word is complete.
    let complete = |item: &Item| item.insert.eq_ignore_ascii_case(typed);
    if !all && found.items.iter().any(|(_, item)| complete(item)) {
        return Vec::new();
    }
    found.items.sort_by_key(|(order, _)| *order);
    found.items.truncate(MAX_ITEMS);
    let mut items: Vec<Item> = Vec::new();
    for (_, item) in found.items {
        if !items.iter().any(|i| i.insert == item.insert && i.detail == item.detail) {
            items.push(item);
        }
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{Kind, TableKind, schema::Column};
    use std::sync::Arc;

    fn schema() -> Schema {
        let table = |schema: &str, name: &str, columns: &[&str]| {
            let column = |name: &&str| Column {
                name: name.to_string(),
                type_name: "text".into(),
                kind: Kind::Text,
                nullable: true,
                default: None,
                auto: false,
                primary: None,
                choices: Vec::new(),
            };
            Arc::new(Table {
                schema: Some(schema.into()),
                name: name.into(),
                kind: TableKind::Table,
                columns: columns.iter().map(column).collect(),
                estimate: None,
                has_rowid: false,
            })
        };
        Schema {
            tables: vec![
                table("app", "users", &["login", "secret"]),
                table("public", "orders", &["id", "user_id", "Total"]),
                table("public", "users", &["id", "email", "order"]),
                table("pg_catalog", "pg_user", &["usename"]),
            ],
            schemas: ["app", "public", "pg_catalog"].map(String::from).to_vec(),
            ..Default::default()
        }
    }

    /// What is suggested at `|`, and the range it replaces.
    fn found(engine: Engine, text: &str, all: bool) -> (Range<usize>, String) {
        let cursor = text.find('|').unwrap();
        let (range, items) = complete(engine, &schema(), &text.replace('|', ""), cursor, all);
        let items: Vec<_> = items.into_iter().map(|item| item.insert).collect();
        (range, items.join(" "))
    }

    fn pg(text: &str) -> String {
        found(Engine::Postgres, text, false).1
    }

    #[test]
    fn suggests_columns() {
        assert_eq!(pg("select em| from users"), "email");
        assert_eq!(pg("select u.| from users u"), "id email \"order\"");
        assert_eq!(pg("select o.| from users u join orders as o on 1=1"), "id user_id \"Total\"");
        assert_eq!(pg("select users.e| from users"), "email");
        assert_eq!(pg("select * from app.users where s|"), "secret select");
        assert_eq!(pg("select app.users.l|"), "login");
        assert_eq!(pg("update users set em| = 1"), "email");
        assert_eq!(pg("insert into users (em|)"), "email");
        assert_eq!(pg("create index i on users (em|"), "email");
        assert_eq!(pg("select extract(year from em|) from users"), "email");
        assert_eq!(pg("select * from users order by id, em|"), "email");
        // Before the tables are known.
        assert_eq!(pg("select ema|"), "email");
        // In several tables at once.
        assert_eq!(pg("select * from users u, orders o where id|"), "u.id o.id user_id");
        assert_eq!(pg("select * from users u join orders o using (i|"), "id interval user_id");
    }

    #[test]
    fn suggests_tables() {
        assert_eq!(pg("select * from us|"), "users app.users pg_catalog.pg_user");
        assert_eq!(pg("select * from |"), "orders users app.users app. public.");
        assert_eq!(pg("select * from public.us|"), "users");
        assert_eq!(pg("select * from users, ord|"), "orders");
        assert_eq!(pg("select * from users u left join ord|"), "orders");
        assert_eq!(pg("insert into ord|"), "orders");
        assert_eq!(pg("drop table if exists ord|"), "orders");
        assert_eq!(pg("create table ord|"), "");
        assert_eq!(pg("select 1; delete from ord|; select 2"), "orders");
        // The open database needs no name in front, others do.
        let mut one = Schema { tables: schema().tables[..1].to_vec(), ..Default::default() };
        let text = "select * from us";
        let insert = |schema: &Schema| {
            complete(Engine::Mysql, schema, text, text.len(), false).1[0].insert.clone()
        };
        assert_eq!(insert(&one), "users");
        one.schemas = vec!["app".into()];
        assert_eq!(insert(&one), "app.users");
    }

    #[test]
    fn suggests_keywords() {
        assert_eq!(pg("sel|"), "select");
        assert_eq!(pg("SEL|"), "SELECT");
        assert_eq!(pg("select 1; sel|"), "select");
        assert_eq!(pg("select * fr|"), "from");
        assert_eq!(pg("select * from users wh|"), "where when");
        assert_eq!(pg("select * from users where id = 1 or|"), "");
        assert_eq!(pg("select * from users where id = 1 ord|"), "order by");
        assert_eq!(pg("select * from users order b|"), "by");
        assert_eq!(pg("select * from users where id is n|"), "null not null");
        assert_eq!(pg("select cou| from users"), "count(");
        assert_eq!(pg("select cou|(*) from users"), "count");
        assert_eq!(found(Engine::Mysql, "select * from orders where id ili|", false).1, "");
    }

    #[test]
    fn stays_out_of_the_way() {
        for text in [
            "select |", "select 'em|", "select 'em|' from users", "select 1 -- em|", "/* em|", "|",
            "select 1.|", "select 12|", "select * from users u|", "select * from users o|",
            "select id as em|", "select * from users|", "select email| from users",
            "select id::te|", "select $$ em|",
        ] {
            assert_eq!(pg(text), "", "{text}");
        }
        assert!(found(Engine::Postgres, "select | from users", true).1.starts_with("id email \"order\""));
        assert!(found(Engine::Postgres, "|", true).1.starts_with("SELECT"));
        assert!(pg("select 1 -- note\n, em| from users").starts_with("email"));
    }

    #[test]
    fn knows_the_scope() {
        // Subqueries see what is around them, not the other way round.
        assert_eq!(pg("select * from users where id in (select tot| from orders)"), "\"Total\"");
        assert_eq!(pg("select * from users where id in (select ema| from orders)"), "email");
        assert_eq!(pg("select tot| from users where id in (select 1 from orders)"), "");
        assert_eq!(pg("select 1 from orders union select tot| from users"), "");
        // Names from the statement itself.
        assert_eq!(pg("with big as (select id, 1 as score from users) select * from bi|"), "big");
        assert_eq!(pg("with big as (select id, 1 as score from users) select b.| from big b"), "id score");
        assert_eq!(pg("with big (x, y) as (select 1, 2) select | from big").as_str(), "");
        assert_eq!(pg("with big (xx, yy) as (select 1, 2) select big.| from big"), "xx yy");
        assert_eq!(pg("select t.| from (select u.*, count(*) n from users u) t"), "id email \"order\" n");
    }

    #[test]
    fn replaces_quoted_names() {
        assert_eq!(found(Engine::Postgres, "select \"To|\" from orders", false), (7..11, "\"Total\"".into()));
        assert_eq!(found(Engine::Postgres, "select \"To| from orders", false).1, "\"Total\"");
        assert_eq!(found(Engine::Mysql, "select `ord| from users", false).1, "`order`");
        assert_eq!(found(Engine::Mysql, "select \"ord| from users", false).1, "");
        assert_eq!(found(Engine::Postgres, "select em|x from users", false).0, 7..9);
    }

    #[test]
    fn is_quick_with_many_tables() {
        let mut schema = schema();
        let table = schema.tables[1].clone();
        schema.tables.extend((0..20_000).map(|ix| {
            Arc::new(Table { name: format!("table_{ix}"), ..(*table).clone() })
        }));
        let start = std::time::Instant::now();
        for text in ["select tot", "select * from tab", "select * from table_19999 where us"] {
            let (_, items) = complete(Engine::Postgres, &schema, text, text.len(), false);
            assert!(!items.is_empty() && items.len() <= MAX_ITEMS);
        }
        // Generous, since tests are not optimized.
        assert!(start.elapsed().as_millis() < 1500, "{:?}", start.elapsed());
        eprintln!("suggestions among 20,000 tables: {:?} for 3", start.elapsed());
    }

    #[test]
    fn survives_deep_nesting() {
        for unit in ["select * from (", "with a as (", "("] {
            let text = unit.repeat(20_000) + "sel";
            assert!(complete(Engine::Postgres, &schema(), &text, text.len(), true).1.is_empty());
        }
    }

    #[test]
    fn survives_nonsense() {
        let pieces = "select|from|with|as|(|)|,|;|.|'|\"|`|[|]|$$|$a$|--|#|/*|*/|/*!|\\|\n| |ä|😀|\u{a0}|1.5|\
                      create|trigger|procedure|begin|end|case|if|then|loop|delimiter|//|users|orders|join|on|\
                      union|update|insert into|e'|:|=|*|password|identified by|\0|order by|explain|returning";
        let pieces: Vec<&str> = pieces.split('|').collect();
        let mut random = 1u64;
        let mut next = |below: usize| {
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (random >> 33) as usize % below
        };
        let schema = schema();
        for _ in 0..400 {
            let mut text = String::new();
            for _ in 0..next(14) {
                text += pieces[next(pieces.len())];
                text += ["", " "][next(2)];
            }
            for engine in [Engine::Postgres, Engine::Mysql, Engine::Sqlite] {
                let mut last = 0;
                for range in sql::split(engine, &text) {
                    assert!(last <= range.start && !text[range.clone()].is_empty(), "{text:?}");
                    last = range.end;
                }
                sql::only_reads(engine, &text);
                crate::db::history::has_secret(engine, &text);
                for cursor in (0..=text.len()).filter(|ix| text.is_char_boundary(*ix)) {
                    sql::statement_at(engine, &text, cursor);
                    let (range, _) = complete(engine, &schema, &text, cursor, true);
                    assert!(text.get(range).is_some(), "{text:?} at {cursor}");
                }
            }
        }
    }

    #[test]
    fn survives_every_cursor() {
        let text = "with \"ä\" as (select 'ü', x.* from (users x), `é`) select \"ä\".*, ((1.5 || $$a$$) \
                    from \"ä\" a join users using (id where not exists (;;) -- ö\n /* */ union select )";
        for engine in [Engine::Postgres, Engine::Mysql, Engine::Sqlite] {
            for cursor in (0..=text.len()).filter(|ix| text.is_char_boundary(*ix)) {
                for text in [text, &text[..cursor], &text[cursor..]] {
                    let cursor = cursor.min(text.len());
                    let cursor = text.floor_char_boundary(cursor);
                    let (range, _) = complete(engine, &schema(), text, cursor, true);
                    assert!(text.get(range).is_some());
                }
            }
        }
    }
}
