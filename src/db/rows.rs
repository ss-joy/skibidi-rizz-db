//! Compact row storage: all cell text of a chunk lives in one allocation.

use super::Engine;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Integer,
    Number,
    Text,
    Bool,
    Temporal,
    Json,
    Binary,
    Uuid,
    Other,
}

impl Kind {
    pub fn is_numeric(self) -> bool {
        matches!(self, Kind::Integer | Kind::Number)
    }

    /// Classifies a declared SQL type name from any of the engines.
    pub fn from_type_name(name: &str) -> Self {
        Self::known(name).unwrap_or_else(|| {
            // SQLite accepts any name; follow its affinity rules.
            let name = name.to_ascii_lowercase();
            let has = |parts: &[&str]| parts.iter().any(|part| name.contains(part));
            match () {
                _ if has(&["[]"]) || name.starts_with('_') => Kind::Other,
                _ if has(&["int"]) => Kind::Integer,
                _ if has(&["char", "text", "clob"]) => Kind::Text,
                _ if has(&["blob"]) => Kind::Binary,
                _ if has(&["real", "floa", "doub"]) => Kind::Number,
                _ => Kind::Other,
            }
        })
    }

    /// The same for a column of this engine. Only in SQLite does the name of
    /// an unknown type say what it is: `print_state` is not an `int`.
    pub fn of(engine: Engine, name: &str) -> Self {
        match engine {
            Engine::Sqlite => Self::from_type_name(name),
            Engine::Postgres if name == "\"char\"" => Kind::Text,
            // Names of other engines, which an enum can have here.
            Engine::Postgres
                if matches!(
                    name,
                    "year" | "set" | "enum" | "string" | "fixed" | "dec" | "number" | "double"
                        | "datetime" | "blob" | "binary" | "clob" | "tinytext" | "longtext"
                ) =>
            {
                Kind::Other
            }
            _ => Self::known(name).unwrap_or(Kind::Other),
        }
    }

    fn known(name: &str) -> Option<Self> {
        let name = name.trim().to_ascii_lowercase();
        let base = name.split(['(', ' ']).next().unwrap_or("");
        Some(match base {
            _ if name.ends_with("[]") => return None,
            "int" | "integer" | "tinyint" | "smallint" | "mediumint" | "bigint" | "int2"
            | "int4" | "int8" | "serial" | "bigserial" | "smallserial" | "oid" | "year" => {
                Kind::Integer
            }
            "real" | "float" | "double" | "decimal" | "numeric" | "float4" | "float8" | "money"
            | "number" | "dec" | "fixed" => Kind::Number,
            "bool" | "boolean" => Kind::Bool,
            "date" | "time" | "timetz" | "datetime" | "timestamp" | "timestamptz" | "interval" => {
                Kind::Temporal
            }
            "json" | "jsonb" => Kind::Json,
            "blob" | "bytea" | "binary" | "varbinary" | "tinyblob" | "mediumblob" | "longblob"
            | "geometry" | "point" | "linestring" | "polygon" | "multipoint" | "multilinestring"
            | "multipolygon" | "geomcollection" | "geometrycollection" | "bit" => Kind::Binary,
            "uuid" => Kind::Uuid,
            "text" | "varchar" | "char" | "character" | "nvarchar" | "nchar" | "clob" | "name"
            | "tinytext" | "mediumtext" | "longtext" | "enum" | "set" | "bpchar" | "citext"
            | "string" => Kind::Text,
            _ => return None,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ColumnMeta {
    pub name: String,
    pub type_name: String,
    pub kind: Kind,
}

impl ColumnMeta {
    pub fn new(name: impl Into<String>, type_name: impl Into<String>) -> Self {
        let type_name = type_name.into();
        Self { name: name.into(), kind: Kind::from_type_name(&type_name), type_name }
    }
}

/// A block of rows, stored row by row.
#[derive(Clone, Debug, Default)]
pub struct Chunk {
    width: usize,
    text: String,
    /// End offset of each cell in `text`; the top bit marks NULL.
    ends: Vec<u64>,
    rows: usize,
}

const NULL_BIT: u64 = 1 << 63;

impl Chunk {
    pub fn new(width: usize) -> Self {
        Self { width, ..Default::default() }
    }

    pub fn len(&self) -> usize {
        self.rows
    }

    pub fn width(&self) -> usize {
        self.width
    }

    /// Approximate memory held by this chunk.
    pub fn bytes(&self) -> usize {
        self.text.len() + self.ends.len() * 8
    }

    pub fn push_null(&mut self) {
        self.ends.push(self.text.len() as u64 | NULL_BIT);
    }

    pub fn push(&mut self, value: &str) {
        self.text.push_str(value);
        self.ends.push(self.text.len() as u64);
    }

    pub fn push_with(&mut self, write: impl FnOnce(&mut String)) {
        write(&mut self.text);
        self.ends.push(self.text.len() as u64);
    }

    pub fn end_row(&mut self) {
        self.rows += 1;
        debug_assert_eq!(self.ends.len(), self.rows * self.width);
    }

    /// `None` for NULL and for cells that do not exist.
    pub fn get(&self, row: usize, col: usize) -> Option<&str> {
        if row >= self.rows || col >= self.width {
            return None;
        }
        let ix = row * self.width + col;
        let end = self.ends[ix];
        if end & NULL_BIT != 0 {
            return None;
        }
        let start = if ix == 0 { 0 } else { self.ends[ix - 1] & !NULL_BIT };
        Some(&self.text[start as usize..end as usize])
    }

    /// Replaces cells of one row by their column.
    pub fn set_row(&mut self, row: usize, values: &[(usize, Option<&str>)]) {
        let mut out = Chunk::new(self.width);
        out.text.reserve(self.text.len());
        out.ends.reserve(self.ends.len());
        for ix in 0..self.rows {
            for col in 0..self.width {
                let new = values.iter().find(|(c, _)| ix == row && *c == col).map(|(_, v)| *v);
                match new.unwrap_or_else(|| self.get(ix, col)) {
                    Some(value) => out.push(value),
                    None => out.push_null(),
                }
            }
            out.end_row();
        }
        *self = out;
    }

    pub fn append(&mut self, other: &Chunk) {
        debug_assert_eq!(self.width, other.width);
        let base = self.text.len() as u64;
        self.text.push_str(&other.text);
        self.ends.extend(other.ends.iter().map(|end| ((end & !NULL_BIT) + base) | (end & NULL_BIT)));
        self.rows += other.rows;
    }

    pub fn reverse(&mut self) {
        let mut out = Chunk::new(self.width);
        out.text.reserve(self.text.len());
        out.ends.reserve(self.ends.len());
        for row in (0..self.rows).rev() {
            for col in 0..self.width {
                match self.get(row, col) {
                    Some(value) => out.push(value),
                    None => out.push_null(),
                }
            }
            out.end_row();
        }
        *self = out;
    }
}

/// Largest binary value of a table that is kept in full; longer ones are shown
/// abbreviated.
pub const MAX_HEX_BYTES: usize = 4096;

/// Writes bytes as `0x…` hex, abbreviated when there are more than `max`.
pub fn write_hex(out: &mut String, bytes: &[u8], max: usize) {
    use std::fmt::Write;
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    out.push_str("0x");
    for byte in bytes.iter().take(max) {
        out.push(DIGITS[usize::from(byte >> 4)].into());
        out.push(DIGITS[usize::from(byte & 15)].into());
    }
    if bytes.len() > max {
        let _ = write!(out, "… ({} bytes)", bytes.len());
    }
}

/// Writes what PostgreSQL sent for a `bytea`, abbreviated like [`write_hex`].
pub fn write_bytea(out: &mut String, text: &str, max: usize) {
    use std::fmt::Write;
    // Servers can be set to another format, which is left alone.
    let bytes = text.strip_prefix("\\x").map_or(0, |digits| digits.len() / 2);
    if bytes > max {
        let _ = write!(out, "{}… ({bytes} bytes)", &text[..2 + 2 * max]);
    } else {
        out.push_str(text);
    }
}

/// Whether this is a binary value that was cut off.
pub fn is_abbreviated(text: &str) -> bool {
    (text.starts_with("0x") || text.starts_with("\\x")) && text.ends_with(" bytes)") && text.contains('…')
}

/// Indents JSON. Numbers keep every digit, and repeated names stay. `None` when
/// it is not valid.
pub fn pretty_json(text: &str) -> Option<String> {
    serde_json::from_str::<serde::de::IgnoredAny>(text).ok()?;
    let mut out = String::with_capacity(text.len() * 2);
    let (mut depth, mut in_text, mut escaped) = (0, false, false);
    let new_line = |out: &mut String, depth: usize| {
        out.push('\n');
        // Deeply nested values would become huge.
        out.extend(std::iter::repeat_n("  ", depth.min(50)));
    };
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if in_text {
            out.push(c);
            in_text = escaped || c != '"';
            escaped = c == '\\' && !escaped;
            continue;
        }
        match c {
            ' ' | '\t' | '\n' | '\r' => {}
            '{' | '[' => {
                out.push(c);
                while chars.next_if(|c| c.is_ascii_whitespace()).is_some() {}
                if let Some(end) = chars.next_if(|c| matches!(c, '}' | ']')) {
                    out.push(end);
                } else {
                    depth += 1;
                    new_line(&mut out, depth);
                }
            }
            '}' | ']' => {
                depth -= 1;
                new_line(&mut out, depth);
                out.push(c);
            }
            ',' => {
                out.push(c);
                new_line(&mut out, depth);
            }
            ':' => out.push_str(": "),
            _ => {
                in_text = c == '"';
                out.push(c);
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Chunk {
        let mut chunk = Chunk::new(2);
        chunk.push("a");
        chunk.push_null();
        chunk.end_row();
        chunk.push("");
        chunk.push("héllo");
        chunk.end_row();
        chunk
    }

    #[test]
    fn distinguishes_null_from_empty() {
        let chunk = sample();
        assert_eq!(chunk.get(0, 0), Some("a"));
        assert_eq!(chunk.get(0, 1), None);
        assert_eq!(chunk.get(1, 0), Some(""));
        assert_eq!(chunk.get(1, 1), Some("héllo"));
        assert_eq!(chunk.get(2, 0), None);
    }

    #[test]
    fn append_and_reverse_keep_cells() {
        let mut chunk = sample();
        chunk.append(&sample());
        assert_eq!(chunk.len(), 4);
        assert_eq!(chunk.get(2, 0), Some("a"));
        assert_eq!(chunk.get(2, 1), None);
        assert_eq!(chunk.get(3, 1), Some("héllo"));
        chunk.reverse();
        assert_eq!(chunk.get(0, 1), Some("héllo"));
        assert_eq!(chunk.get(1, 1), None);
        assert_eq!(chunk.get(3, 0), Some("a"));
    }

    #[test]
    fn replaces_cells() {
        let mut chunk = sample();
        chunk.set_row(1, &[(0, None), (1, Some("x"))]);
        assert_eq!((chunk.get(0, 0), chunk.get(0, 1)), (Some("a"), None));
        assert_eq!((chunk.get(1, 0), chunk.get(1, 1)), (None, Some("x")));
        assert_eq!(chunk.len(), 2);
        let mut long = String::new();
        write_hex(&mut long, &[7; MAX_HEX_BYTES + 1], MAX_HEX_BYTES);
        assert!(is_abbreviated(&long) && !is_abbreviated("0x07"));
        long.clear();
        write_bytea(&mut long, "\\x070707", 2);
        assert_eq!(long, "\\x0707… (3 bytes)");
        assert!(is_abbreviated(&long));
        long.clear();
        write_bytea(&mut long, "\\x070707", 3);
        assert_eq!(long, "\\x070707");
        long.clear();
        write_hex(&mut long, &[0xa7; MAX_HEX_BYTES + 1], usize::MAX);
        assert_eq!(long, format!("0x{}", "a7".repeat(MAX_HEX_BYTES + 1)));
    }

    #[test]
    fn json_is_only_indented() {
        let text = r#"{"b":12345678901234567890.10,"a" : [1.10, {}, [ ]], "a":"x\\\", {[:"}"#;
        let pretty = "{\n  \"b\": 12345678901234567890.10,\n  \"a\": [\n    1.10,\n    {},\n    []\n  ],\n  \
                      \"a\": \"x\\\\\\\", {[:\"\n}";
        assert_eq!(pretty_json(text).as_deref(), Some(pretty));
        assert_eq!(pretty_json(" 1 ").as_deref(), Some("1"));
        assert_eq!(pretty_json("{'a': 1}"), None);
        let known: serde_json::Value = serde_json::from_str(r#"{"a":[1,{"b":null}],"c":{}}"#).unwrap();
        assert_eq!(pretty_json(&known.to_string()), serde_json::to_string_pretty(&known).ok());
    }

    #[test]
    fn classifies_types() {
        for (name, kind) in [
            ("INTEGER", Kind::Integer),
            ("bigint(20) unsigned", Kind::Integer),
            ("numeric(10,2)", Kind::Number),
            ("double precision", Kind::Number),
            ("character varying(255)", Kind::Text),
            ("timestamp with time zone", Kind::Temporal),
            ("jsonb", Kind::Json),
            ("integer[]", Kind::Other),
            ("", Kind::Other),
            ("_int4", Kind::Other),
            ("UNSIGNED BIG INT", Kind::Integer),
            ("native character(70)", Kind::Text),
        ] {
            assert_eq!(Kind::from_type_name(name), kind, "{name}");
        }
        for (name, kind) in [
            ("bigint", Kind::Integer),
            ("character varying(255)", Kind::Text),
            ("\"char\"", Kind::Text),
            ("appointment", Kind::Other),
            ("year", Kind::Other),
            ("context", Kind::Other),
        ] {
            assert_eq!(Kind::of(Engine::Postgres, name), kind, "{name}");
        }
        for name in ["print_state", "int4range", "print.context", "int4multirange", "_text"] {
            assert_eq!(Kind::of(Engine::Postgres, name), Kind::Other, "{name}");
        }
        assert_eq!(Kind::of(Engine::Postgres, "character varying(9)"), Kind::Text);
        assert_eq!(Kind::of(Engine::Mysql, "bigint unsigned"), Kind::Integer);
        assert_eq!(Kind::of(Engine::Mysql, "multipoint"), Kind::Binary);
    }
}
