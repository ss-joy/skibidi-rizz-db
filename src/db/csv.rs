//! Reading CSV files, and finding out what is in them.

use super::{CANCELLED, CancellationToken, Engine, Result};
use encoding_rs::{Decoder, Encoding, UTF_8, WINDOWS_1252};
use std::{fs::File, io::Read, path::Path, time::SystemTime};

const BLOCK: usize = 256 * 1024;
/// A larger field means that a quote is missing somewhere.
const MAX_FIELD: usize = 64 * 1024 * 1024;
/// How much of the file decides about the separator and the header.
const SAMPLE: usize = 64 * 1024;
const SAMPLE_ROWS: usize = 3;

pub const SEPARATORS: [(u8, &str); 4] =
    [(b',', "Comma"), (b';', "Semicolon"), (b'\t', "Tab"), (b'|', "Vertical bar")];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Field<'a> {
    pub text: &'a str,
    /// `""` is an empty text, while nothing at all means that there is no value.
    pub quoted: bool,
}

/// One line of the file, or several when a quoted field contains line breaks.
#[derive(Default)]
pub struct Record {
    text: String,
    ends: Vec<(usize, bool)>,
    /// Where it starts, counted from 1.
    pub line: u64,
}

impl Record {
    pub fn len(&self) -> usize {
        self.ends.len()
    }

    pub fn get(&self, ix: usize) -> Option<Field<'_>> {
        let (end, quoted) = *self.ends.get(ix)?;
        let start = if ix == 0 { 0 } else { self.ends[ix - 1].0 };
        Some(Field { text: &self.text[start..end], quoted })
    }

    pub fn fields(&self) -> impl Iterator<Item = Field<'_>> {
        (0..self.len()).filter_map(|ix| self.get(ix))
    }

    fn is_blank(&self) -> bool {
        self.fields().all(|field| field.text.is_empty() && !field.quoted)
    }

    fn end_field(&mut self, quoted: bool) {
        self.ends.push((self.text.len(), quoted));
    }
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Start,
    Plain,
    Quoted,
    /// After a quote inside of a quoted field, which ends it unless another
    /// quote follows.
    Closing,
}

pub struct Reader<R> {
    source: R,
    decoder: Decoder,
    separator: u8,
    block: Vec<u8>,
    text: String,
    pos: usize,
    line: u64,
    /// The line ended with `\r`, so that a `\n` still belongs to it.
    skip_newline: bool,
    finished: bool,
    /// Some bytes did not fit the encoding.
    pub malformed: bool,
}

impl<R: Read> Reader<R> {
    pub fn new(source: R, encoding: &'static Encoding, separator: u8) -> Self {
        Self {
            source,
            decoder: encoding.new_decoder_with_bom_removal(),
            separator,
            block: vec![0; BLOCK],
            text: String::new(),
            pos: 0,
            line: 1,
            skip_newline: false,
            finished: false,
            malformed: false,
        }
    }

    /// Returns whether there is more text.
    fn fill(&mut self) -> Result<bool> {
        self.text.clear();
        self.pos = 0;
        while self.text.is_empty() && !self.finished {
            let count = loop {
                match self.source.read(&mut self.block) {
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    other => break other.map_err(|e| format!("Could not read the file: {e}"))?,
                }
            };
            self.finished = count == 0;
            let block = &self.block[..count];
            let needed = self.decoder.max_utf8_buffer_length(count).unwrap_or(count * 3 + 16);
            self.text.reserve(needed);
            let (_, _, malformed) =
                self.decoder.decode_to_string(block, &mut self.text, self.finished);
            self.malformed |= malformed;
        }
        Ok(!self.text.is_empty())
    }

    /// Reads the next line that is not blank. Returns false at the end.
    pub fn next(&mut self, record: &mut Record) -> Result<bool> {
        loop {
            if !self.next_line(record)? {
                return Ok(false);
            }
            if record.len() > 1 || !record.is_blank() {
                return Ok(true);
            }
        }
    }

    /// Like [`Self::next`], including blank lines.
    pub fn next_line(&mut self, record: &mut Record) -> Result<bool> {
        record.text.clear();
        record.ends.clear();
        record.line = self.line;
        let (mut state, mut quoted, mut opened, mut start) = (State::Start, false, 0, 0);
        loop {
            if self.pos == self.text.len() && !self.fill()? {
                if state == State::Quoted {
                    return Err(format!("The quote that starts on line {opened} never ends"));
                }
                if state == State::Start && record.ends.is_empty() {
                    return Ok(false);
                }
                record.end_field(quoted && state != State::Start);
                return Ok(true);
            }
            let rest = &self.text.as_bytes()[self.pos..];
            if std::mem::take(&mut self.skip_newline) && rest[0] == b'\n' {
                self.pos += 1;
                continue;
            }
            match state {
                State::Start => {
                    start = record.text.len();
                    quoted = rest[0] == b'"';
                    if quoted {
                        opened = self.line;
                        self.pos += 1;
                    }
                    state = if quoted { State::Quoted } else { State::Plain };
                }
                State::Quoted => {
                    let found = memchr::memchr(b'"', rest);
                    let count = found.unwrap_or(rest.len());
                    self.line += memchr::memchr_iter(b'\n', &rest[..count]).count() as u64;
                    record.text.push_str(&self.text[self.pos..self.pos + count]);
                    self.pos += count;
                    if found.is_some() {
                        self.pos += 1;
                        state = State::Closing;
                    }
                }
                State::Closing if rest[0] == b'"' => {
                    record.text.push('"');
                    self.pos += 1;
                    state = State::Quoted;
                }
                State::Closing => state = State::Plain,
                State::Plain => {
                    let found = memchr::memchr3(self.separator, b'\n', b'\r', rest);
                    let count = found.unwrap_or(rest.len());
                    let end = found.map(|ix| rest[ix]);
                    record.text.push_str(&self.text[self.pos..self.pos + count]);
                    self.pos += count;
                    if let Some(end) = end {
                        self.pos += 1;
                        record.end_field(quoted);
                        if end != self.separator {
                            self.line += 1;
                            self.skip_newline = end == b'\r';
                            return Ok(true);
                        }
                        state = State::Start;
                        // `a,` ends with an empty field.
                        quoted = false;
                    }
                }
            }
            if record.text.len() - start.min(record.text.len()) > MAX_FIELD {
                return Err(format!("The field on line {} is too long. Is a quote missing?", record.line));
            }
        }
    }
}

/// How to read a file.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Format {
    pub encoding: &'static Encoding,
    pub separator: u8,
    /// The first line holds the names of the columns.
    pub header: bool,
}

/// Makes a guess that the user can correct.
pub fn detect(path: &Path) -> Result<Format> {
    let mut start = Vec::new();
    open(path)?
        .take(SAMPLE as u64)
        .read_to_end(&mut start)
        .map_err(|e| format!("Could not read {}: {e}", path.display()))?;
    if start.starts_with(b"PK\x03\x04") || start.starts_with(b"\xd0\xcf\x11\xe0") {
        return Err("This is a spreadsheet, not a CSV file. \
                    Open it in Excel or LibreOffice and save it as CSV first."
            .into());
    }
    let encoding = Encoding::for_bom(&start).map_or(UTF_8, |(encoding, _)| encoding);
    if encoding == UTF_8 && start.contains(&0) {
        return Err("This is not a text file".into());
    }
    let read = |separator| {
        let mut reader = Reader::new(&start[..], encoding, separator);
        let (mut record, mut rows) = (Record::default(), Vec::new());
        while rows.len() < 50 && matches!(reader.next(&mut record), Ok(true)) {
            rows.push(record.fields().map(|f| f.text.to_string()).collect::<Vec<_>>());
        }
        // The sample can end in the middle of a line.
        if rows.len() > 1 && start.len() == SAMPLE && reader.finished {
            rows.pop();
        }
        rows
    };
    let score = |rows: &[Vec<String>]| {
        let width = rows.first().map_or(0, Vec::len);
        let same = rows.iter().filter(|row| row.len() == width).count();
        if width > 1 { (same * 100 / rows.len(), width) } else { (0, 0) }
    };
    // The first of the best ones.
    let best = SEPARATORS.iter().rev().max_by_key(|(separator, _)| score(&read(*separator)));
    let separator = best.map_or(b',', |(separator, _)| *separator);
    let header = read(separator).first().is_some_and(|names| {
        let is_value = |(ix, name): (usize, &String)| {
            let mut guess = Guess::default();
            guess.observe(Field { text: name, quoted: false });
            // Some programs put row numbers first, without a name for them.
            let is_numbers = ix == 0 && names.len() > 1;
            guess.kind(Engine::Postgres) != Type::Text || name.trim().is_empty() && !is_numbers
        };
        !names.iter().enumerate().any(is_value)
    });
    Ok(Format { encoding, separator, header })
}

fn open(path: &Path) -> Result<File> {
    let file = File::open(path).map_err(|e| format!("Could not open {}: {e}", path.display()))?;
    match file.metadata() {
        Ok(data) if data.is_dir() => Err(format!("{} is a folder", path.display())),
        _ => Ok(file),
    }
}

pub fn reader(path: &Path, format: Format) -> Result<Reader<File>> {
    Ok(Reader::new(open(path)?, format.encoding, format.separator))
}

/// Tells whether a file was changed: its size, and when it was written.
pub type Stamp = Option<(u64, SystemTime)>;

pub fn stamp(path: &Path) -> Stamp {
    let data = std::fs::metadata(path).ok()?;
    Some((data.len(), data.modified().ok()?))
}

/// Everything there is to know about a file before importing it.
#[derive(Clone, Debug)]
pub struct Scan {
    pub format: Format,
    pub stamp: Stamp,
    pub columns: Vec<Profile>,
    pub rows: u64,
    /// Lines with fewer fields than there are columns.
    pub short: u64,
}

#[derive(Clone, Debug)]
pub struct Profile {
    /// From the first line, if that holds names.
    pub name: String,
    /// The first few values.
    pub sample: Vec<String>,
    pub guess: Guess,
}

/// Reads the whole file, so that the types fit every line of it.
pub fn scan(path: &Path, mut format: Format, cancel: &CancellationToken) -> Result<Scan> {
    let stamp = stamp(path);
    loop {
        let mut reader = reader(path, format)?;
        let scan = scan_with(&mut reader, format, cancel);
        if !reader.malformed {
            return scan.map(|scan| Scan { stamp, ..scan });
        }
        if format.encoding != UTF_8 {
            return Err(format!("This file is damaged. Not all of it is {} text.", format.encoding.name()));
        }
        // What Excel writes in most of Europe and America.
        format.encoding = WINDOWS_1252;
    }
}

fn scan_with(
    reader: &mut Reader<File>,
    format: Format,
    cancel: &CancellationToken,
) -> Result<Scan> {
    let mut record = Record::default();
    let mut scan = Scan { format, stamp: None, columns: Vec::new(), rows: 0, short: 0 };
    while next_row(reader, &mut record, scan.columns.len())? {
        if scan.rows % 1024 == 0 && cancel.is_cancelled() {
            return Err(CANCELLED.into());
        }
        if scan.columns.is_empty() {
            let named = format.header;
            scan.columns = record
                .fields()
                .map(|field| Profile {
                    name: if named { field.text.trim().to_string() } else { String::new() },
                    sample: Vec::new(),
                    guess: Guess::default(),
                })
                .collect();
            if named {
                continue;
            }
        }
        let width = scan.columns.len();
        if record.fields().skip(width).any(|field| !field.text.is_empty()) {
            return Err(format!(
                "Line {} has {} fields, but there are only {width} columns. \
                 Is this the right separator?",
                record.line,
                record.len()
            ));
        }
        scan.rows += 1;
        scan.short += u64::from(record.len() < width);
        for (field, column) in record.fields().zip(&mut scan.columns) {
            column.guess.observe(field);
            if column.sample.len() < SAMPLE_ROWS && !field.text.trim().is_empty() {
                column.sample.push(field.text.chars().take(80).collect());
            }
        }
        for column in scan.columns.iter_mut().skip(record.len()) {
            column.guess.observe(Field { text: "", quoted: false });
        }
    }
    if scan.columns.is_empty() {
        return Err("This file is empty".into());
    }
    Ok(scan)
}

/// Reads the next row of a file with `width` columns, 0 while that is unknown.
/// Blank lines are skipped, except where they are rows without a value.
pub fn next_row<R: Read>(reader: &mut Reader<R>, record: &mut Record, width: usize) -> Result<bool> {
    if width == 1 { reader.next_line(record) } else { reader.next(record) }
}

/// The types a new table can have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Type {
    Text,
    Integer,
    Number,
    Bool,
    Date,
    DateTime,
}

impl Type {
    pub const ALL: [Type; 6] =
        [Type::Text, Type::Integer, Type::Number, Type::Bool, Type::Date, Type::DateTime];

    pub fn label(self) -> &'static str {
        match self {
            Type::Text => "Text",
            Type::Integer => "Whole number",
            Type::Number => "Number",
            Type::Bool => "Yes or no",
            Type::Date => "Date",
            Type::DateTime => "Date and time",
        }
    }
}

/// What the values of a column have in common.
#[derive(Clone, Debug)]
pub struct Guess {
    values: u64,
    pub has_missing: bool,
    integer: bool,
    number: bool,
    bool: bool,
    date: bool,
    datetime: bool,
    /// Digits before and after the decimal point.
    whole: usize,
    fraction: usize,
    exponent: bool,
    /// The longest value in bytes.
    longest: usize,
    /// The last number, as long as they only go up.
    rising: Option<i64>,
}

impl Default for Guess {
    fn default() -> Self {
        Self {
            values: 0,
            has_missing: false,
            integer: true,
            number: true,
            bool: true,
            date: true,
            datetime: true,
            whole: 0,
            fraction: 0,
            exponent: false,
            longest: 0,
            rising: Some(i64::MIN),
        }
    }
}

impl Guess {
    fn observe(&mut self, field: Field) {
        self.longest = self.longest.max(field.text.len());
        let text = field.text.trim();
        if text.is_empty() || is_null_word(field) {
            self.has_missing = true;
            return;
        }
        self.values += 1;
        if self.integer || self.number {
            match Number::parse(text) {
                Some(number) => {
                    self.whole = self.whole.max(number.whole);
                    self.fraction = self.fraction.max(number.fraction);
                    self.exponent |= number.exponent;
                    let value = text.parse::<i64>().ok();
                    self.integer &= value.is_some();
                    self.rising = value.filter(|n| self.rising.is_some_and(|last| *n > last));
                }
                None => (self.integer, self.number, self.rising) = (false, false, None),
            }
        }
        self.bool = self.bool
            && (text.eq_ignore_ascii_case("true") || text.eq_ignore_ascii_case("false"));
        self.date = self.date && is_date(text);
        self.datetime = self.datetime && is_datetime(text);
    }

    pub fn kind(&self, engine: Engine) -> Type {
        if self.values == 0 {
            Type::Text
        } else if self.integer {
            Type::Integer
        } else if self.number && (self.whole + self.fraction <= 15 || !self.is_rounded(engine)) {
            Type::Number
        } else if self.bool {
            Type::Bool
        } else if self.date {
            Type::Date
        } else if self.datetime {
            Type::DateTime
        } else {
            Type::Text
        }
    }

    /// Whether the type for numbers only keeps the first 15 digits.
    fn is_rounded(&self, engine: Engine) -> bool {
        match engine {
            Engine::Sqlite => true,
            Engine::Mysql => self.sql_type(engine, Type::Number) == "double",
            Engine::Postgres => false,
        }
    }

    /// Every row has another number, so that it can tell them apart.
    pub fn is_key(&self) -> bool {
        self.values > 0 && self.integer && !self.has_missing && self.rising.is_some()
    }

    pub fn sql_type(&self, engine: Engine, kind: Type) -> String {
        let (postgres, mysql) = (engine == Engine::Postgres, engine == Engine::Mysql);
        match kind {
            Type::Text if mysql && self.longest > 65_535 => "longtext".into(),
            Type::Text => "text".into(),
            Type::Integer if engine == Engine::Sqlite => "integer".into(),
            Type::Integer => "bigint".into(),
            Type::Number if postgres => "numeric".into(),
            Type::Number if mysql => {
                // With room for larger numbers later.
                let digits = self.whole.max(16) + self.fraction;
                if self.number && !self.exponent && digits <= 65 && self.fraction <= 30 {
                    format!("decimal({digits},{})", self.fraction)
                } else {
                    "double".into()
                }
            }
            Type::Number => "real".into(),
            Type::Bool => "boolean".into(),
            Type::Date => "date".into(),
            Type::DateTime if postgres => "timestamp".into(),
            Type::DateTime if mysql => "datetime(6)".into(),
            Type::DateTime => "datetime".into(),
        }
    }
}

/// How other programs write a missing value.
pub fn is_null_word(field: Field) -> bool {
    !field.quoted && (field.text == "\\N" || field.text.eq_ignore_ascii_case("null"))
}

struct Number {
    whole: usize,
    fraction: usize,
    exponent: bool,
}

impl Number {
    /// Not for `007` or `+49`, which lose something as a number.
    fn parse(text: &str) -> Option<Self> {
        let digits = text.strip_prefix('-').unwrap_or(text);
        let (digits, exponent) = match digits.split_once(['e', 'E']) {
            Some((digits, exponent)) => (digits, Some(exponent)),
            None => (digits, None),
        };
        let (whole, fraction) = match digits.split_once('.') {
            Some((whole, fraction)) => (whole, Some(fraction)),
            None => (digits, None),
        };
        let all_digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        let valid = all_digits(whole)
            && fraction.is_none_or(all_digits)
            && exponent.is_none_or(|e| all_digits(e.strip_prefix(['+', '-']).unwrap_or(e)) && e.len() < 4)
            && (whole == "0" || !whole.starts_with('0'))
            // `1E400` is more likely a code, and would become infinity.
            && (exponent.is_none() || text.parse::<f64>().is_ok_and(f64::is_normal));
        valid.then(|| Self {
            whole: whole.len(),
            fraction: fraction.map_or(0, str::len),
            exponent: exponent.is_some(),
        })
    }
}

/// `2024-12-31`
fn is_date(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    let number = |range: std::ops::Range<usize>| -> Option<u32> {
        bytes[range].iter().try_fold(0, |n, b| b.is_ascii_digit().then(|| n * 10 + u32::from(b - b'0')))
    };
    let (Some(year), Some(month), Some(day)) = (number(0..4), number(5..7), number(8..10)) else {
        return false;
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        4 | 6 | 9 | 11 => 30,
        2 => 28 + u32::from(leap),
        _ => 31,
    };
    year >= 1000 && (1..=12).contains(&month) && (1..=days).contains(&day)
}

/// `2024-12-31 23:59`, also with seconds and parts of them. A time zone would
/// get lost.
fn is_datetime(text: &str) -> bool {
    let Some((date, time)) = text.split_once([' ', 'T']) else { return false };
    let (time, fraction) = match time.split_once('.') {
        Some((time, fraction)) => (time, Some(fraction)),
        None => (time, None),
    };
    let mut parts = time.split(':');
    let mut part = |max: u32| {
        parts.next().is_some_and(|part| {
            part.len() == 2
                && part.bytes().all(|b| b.is_ascii_digit())
                && part.parse::<u32>().is_ok_and(|n| n <= max)
        })
    };
    let (minutes, seconds) = (part(23) && part(59), time.len() == 5 || part(59));
    is_date(date)
        && minutes
        && seconds
        && parts.next().is_none()
        && fraction.is_none_or(|f| {
            time.len() == 8 && (1..=6).contains(&f.len()) && f.bytes().all(|b| b.is_ascii_digit())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Returns a few bytes at a time, to cut everything everywhere.
    struct Slow<'a>(&'a [u8], usize);

    impl Read for Slow<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let count = self.1.min(self.0.len()).min(buf.len());
            buf[..count].copy_from_slice(&self.0[..count]);
            self.0 = &self.0[count..];
            Ok(count)
        }
    }

    fn read(text: &[u8], encoding: &'static Encoding, step: usize) -> Result<Vec<(u64, String)>> {
        let mut reader = Reader::new(Slow(text, step), encoding, b',');
        let (mut record, mut out) = (Record::default(), Vec::new());
        while reader.next(&mut record)? {
            let fields = record.fields().map(|f| match f.quoted {
                true => format!("<{}>", f.text),
                false => f.text.to_string(),
            });
            out.push((record.line, fields.collect::<Vec<_>>().join("|")));
        }
        Ok(out)
    }

    #[test]
    fn reads_every_kind_of_field() {
        let text = "a,b\r\n1,\"x, \"\"y\"\"\nz\"\r\n,\"\"\n\n\"q\"r,ä😀\r5,\n6,7";
        for step in 1..text.len() {
            let rows = read(text.as_bytes(), UTF_8, step).unwrap();
            let expected = [
                (1, "a|b"),
                (2, "1|<x, \"y\"\nz>"),
                (4, "|<>"),
                (6, "<qr>|ä😀"),
                (7, "5|"),
                (8, "6|7"),
            ];
            let rows: Vec<_> = rows.iter().map(|(line, text)| (*line, &**text)).collect();
            assert_eq!(rows, expected, "{step} bytes");
        }
        let error = read(b"a,b\n1,\"x\n2,3\n", UTF_8, 4).unwrap_err();
        assert_eq!(error, "The quote that starts on line 2 never ends");
        assert_eq!(read(b"", UTF_8, 4), Ok(vec![]));
        assert_eq!(read(b"\xef\xbb\xbfa,b", UTF_8, 1).unwrap()[0].1, "a|b");
        let utf16: Vec<u8> = "\u{feff}a,😀\n".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(read(&utf16, encoding_rs::UTF_16LE, 3).unwrap()[0].1, "a|😀");
    }

    fn scanned(name: &str, bytes: &[u8]) -> Result<Scan> {
        let path = std::env::temp_dir().join(format!("skibidi-csv-{name}-{}", std::process::id()));
        std::fs::write(&path, bytes).unwrap();
        let result =
            detect(&path).and_then(|format| scan(&path, format, &CancellationToken::new()));
        std::fs::remove_file(&path).unwrap();
        result
    }

    fn names(scan: &Scan) -> Vec<&str> {
        scan.columns.iter().map(|c| &*c.name).collect()
    }

    #[test]
    fn finds_out_the_format() {
        let scan = scanned("semicolon", b"name;price\nM\xfcller;1,5\nb;2,5\n").unwrap();
        assert_eq!((scan.format.separator, scan.format.header), (b';', true));
        assert_eq!(scan.format.encoding, WINDOWS_1252);
        assert_eq!((names(&scan), scan.rows), (vec!["name", "price"], 2));
        assert_eq!(scan.columns[0].sample, ["Müller", "b"]);

        let scan = scanned("plain", b"1,2024-01-01\n2,2024-01-02\n").unwrap();
        assert_eq!((scan.format.separator, scan.format.header, scan.rows), (b',', false, 2));
        let scan = scanned("numbered", b",name\n0,x\n1,y\n").unwrap();
        assert!(scan.format.header && names(&scan) == ["", "name"]);
        let scan = scanned("tab", b"a\tb, c\n1\tx, y, z\n").unwrap();
        assert_eq!(scan.format.separator, b'\t');
        // A blank line is a missing value here.
        let scan = scanned("one", b"name\nx\n\ny\n").unwrap();
        assert_eq!((scan.rows, scan.columns[0].guess.has_missing), (3, true));
        let scan = scanned("short", b"a,b,c\n1,2\n\n1,2,3,,\n").unwrap();
        assert_eq!((scan.rows, scan.short), (2, 1));

        let error = |name, bytes: &[u8]| scanned(name, bytes).unwrap_err();
        assert!(error("wide", b"a,b\n1,2\n1,2,3\n").starts_with("Line 3 has 3 fields"));
        assert!(error("xlsx", b"PK\x03\x04...").contains("spreadsheet"));
        assert_eq!(error("binary", b"ab\0c"), "This is not a text file");
        assert_eq!(error("empty", b"\n"), "This file is empty");
        assert!(error("odd", b"\xff\xfea\0,\0b\0\n\0c").contains("damaged"));
    }

    #[test]
    fn finds_out_the_types() {
        use Engine::*;
        let of = |values: &[&str]| {
            let mut guess = Guess::default();
            values.iter().for_each(|text| guess.observe(Field { text, quoted: false }));
            guess
        };
        for (values, kind) in [
            (&["1", " -20 ", ""][..], Type::Integer),
            (&["1", "2.50", "NULL"], Type::Number),
            (&["1e5", "0.1"], Type::Number),
            (&["007", "123"], Type::Text),
            (&["+4912", "1"], Type::Text),
            (&["1,5"], Type::Text),
            (&["99999999999999999999"], Type::Number),
            (&["true", "FALSE"], Type::Bool),
            (&["true", "1"], Type::Text),
            (&["2024-02-29"], Type::Date),
            (&["2023-02-29"], Type::Text),
            (&["01/02/2024"], Type::Text),
            (&["2024-02-29 12:30", "2024-02-29T12:30:59.123"], Type::DateTime),
            (&["2024-02-29", "2024-02-29 12:30"], Type::Text),
            (&["2024-02-29 12:30:00+02"], Type::Text),
            (&["2024-02-29 24:30:00"], Type::Text),
            (&["", ""], Type::Text),
            (&["NaN"], Type::Text),
        ] {
            assert_eq!(of(values).kind(Postgres), kind, "{values:?}");
        }
        assert_eq!(of(&["1234567890.123456789"]).kind(Sqlite), Type::Text);
        assert_eq!(of(&["1.5e3", "2e-7"]).kind(Sqlite), Type::Number);
        assert_eq!(of(&["1E400"]).kind(Sqlite), Type::Text);
        assert_eq!(of(&["1e-400"]).kind(Mysql), Type::Text);
        assert_eq!(of(&["1.2345678901234567e3"]).kind(Mysql), Type::Text);
        assert_eq!(of(&["12345678901234567890.5"]).kind(Mysql), Type::Number);
        assert_eq!(of(&["1.25", "300"]).sql_type(Mysql, Type::Number), "decimal(18,2)");
        assert_eq!(of(&["1e3"]).sql_type(Mysql, Type::Number), "double");
        assert!(of(&["1", "3", "10"]).is_key());
        assert!(!of(&["1", "3", "3"]).is_key());
        assert!(!of(&["1", ""]).is_key());
        assert!(!of(&["2", "1", "3"]).is_key());
    }
}
