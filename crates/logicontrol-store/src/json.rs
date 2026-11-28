// SPDX-License-Identifier: GPL-3.0-or-later

//! The small part of System.Text.Json's behaviour the persisted files depend on:
//! the default string escaping, the `DateTimeOffset` text format, an indented
//! writer (two spaces, CRLF) and tolerant, case-insensitive reading helpers.

use crate::text::eq_ordinal_ignore_case;
use serde_json::{Map, Value};
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time, UtcOffset};

/// Appends `value` as a JSON string literal escaped like System.Text.Json's
/// default `JavaScriptEncoder`: printable ASCII except `" & ' + < > \``
/// passes through, `\n \r \t \b \f \\` use short escapes, everything else
/// (controls, U+007F, all non-ASCII) is `\uXXXX` with upper-case hex,
/// astral characters as surrogate pairs.
pub fn write_string(out: &mut String, value: &str) {
    out.push('"');
    for c in value.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\\' => out.push_str("\\\\"),
            '"' | '&' | '\'' | '+' | '<' | '>' | '`' => push_unicode_escape(out, c as u16),
            ' '..='~' => out.push(c),
            _ => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    push_unicode_escape(out, *unit);
                }
            }
        }
    }
    out.push('"');
}

fn push_unicode_escape(out: &mut String, unit: u16) {
    use std::fmt::Write;
    let _ = write!(out, "\\u{unit:04X}");
}

/// Formats a `DateTimeOffset` as System.Text.Json writes it:
/// `yyyy-MM-ddTHH:mm:ss[.fffffff]±HH:mm`, the fraction in 100 ns ticks with
/// trailing zeros removed (omitted when zero). A zero offset is `+00:00`.
pub fn format_timestamp(value: OffsetDateTime) -> String {
    let ticks = value.nanosecond() / 100;
    let mut text = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        value.year(),
        u8::from(value.month()),
        value.day(),
        value.hour(),
        value.minute(),
        value.second()
    );
    if ticks != 0 {
        let fraction = format!("{ticks:07}");
        text.push('.');
        text.push_str(fraction.trim_end_matches('0'));
    }
    let offset = value.offset();
    let total_minutes = offset.whole_minutes();
    let sign = if total_minutes < 0 { '-' } else { '+' };
    let minutes = total_minutes.unsigned_abs();
    text.push_str(&format!("{sign}{:02}:{:02}", minutes / 60, minutes % 60));
    text
}

/// Appends a quoted, unescaped `DateTimeOffset` (see [`IndentedWriter::timestamp`]).
pub fn push_timestamp(out: &mut String, value: OffsetDateTime) {
    out.push('"');
    out.push_str(&format_timestamp(value));
    out.push('"');
}

/// Truncates a timestamp to the 100 ns resolution .NET stores.
pub fn to_ticks_precision(value: OffsetDateTime) -> OffsetDateTime {
    let nanos = value.nanosecond();
    value
        .replace_nanosecond(nanos - nanos % 100)
        .unwrap_or(value)
}

/// `default(DateTimeOffset)`: 0001-01-01T00:00:00+00:00.
pub fn dotnet_min_timestamp() -> OffsetDateTime {
    PrimitiveDateTime::new(
        Date::from_calendar_date(1, Month::January, 1).unwrap_or(Date::MIN),
        Time::MIDNIGHT,
    )
    .assume_utc()
}

/// Parses the ISO 8601 profile System.Text.Json accepts for `DateTimeOffset`:
/// `yyyy-MM-dd[THH:mm[:ss[.f+]]][Z|±HH[:mm]]`. Fractions beyond 7 digits are
/// truncated. A value without an offset is taken as UTC (.NET would use the
/// machine's local offset, which is not reproducible).
pub fn parse_timestamp(text: &str) -> Option<OffsetDateTime> {
    let b = text.as_bytes();
    let digits = |range: std::ops::Range<usize>| -> Option<u32> {
        let slice = b.get(range)?;
        if slice.is_empty() || !slice.iter().all(u8::is_ascii_digit) {
            return None;
        }
        slice
            .iter()
            .try_fold(0u32, |acc, d| Some(acc * 10 + u32::from(d - b'0')))
    };
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let year = digits(0..4)?;
    let month = digits(5..7)?;
    let day = digits(8..10)?;
    let mut index = 10;
    let (mut hour, mut minute, mut second, mut nanos) = (0, 0, 0, 0u32);
    let mut has_time = false;
    if index < b.len() && b[index] == b'T' {
        has_time = true;
        hour = digits(index + 1..index + 3)?;
        if b.get(index + 3) != Some(&b':') {
            return None;
        }
        minute = digits(index + 4..index + 6)?;
        index += 6;
        if b.get(index) == Some(&b':') {
            second = digits(index + 1..index + 3)?;
            index += 3;
            if b.get(index) == Some(&b'.') {
                index += 1;
                let start = index;
                while index < b.len() && b[index].is_ascii_digit() {
                    index += 1;
                }
                let fraction = &b[start..index];
                if fraction.is_empty() || fraction.len() > 16 {
                    return None;
                }
                let mut ticks = 0u32;
                for position in 0..7 {
                    ticks = ticks * 10 + fraction.get(position).map_or(0, |d| u32::from(d - b'0'));
                }
                nanos = ticks * 100;
            }
        }
    }
    let offset = if index == b.len() {
        UtcOffset::UTC
    } else if !has_time {
        return None;
    } else if b[index] == b'Z' && index + 1 == b.len() {
        UtcOffset::UTC
    } else if b[index] == b'+' || b[index] == b'-' {
        let negative = b[index] == b'-';
        let offset_hours = digits(index + 1..index + 3)?;
        let offset_minutes = match b.len() - index {
            3 => 0,
            6 if b[index + 3] == b':' => digits(index + 4..index + 6)?,
            _ => return None,
        };
        if offset_hours > 14 || offset_minutes > 59 || (offset_hours == 14 && offset_minutes != 0) {
            return None;
        }
        let total = (offset_hours * 3600 + offset_minutes * 60) as i32;
        UtcOffset::from_whole_seconds(if negative { -total } else { total }).ok()?
    } else {
        return None;
    };
    if year == 0 {
        return None;
    }
    let date = Date::from_calendar_date(
        i32::try_from(year).ok()?,
        Month::try_from(u8::try_from(month).ok()?).ok()?,
        u8::try_from(day).ok()?,
    )
    .ok()?;
    let time = Time::from_hms_nano(
        u8::try_from(hour).ok()?,
        u8::try_from(minute).ok()?,
        u8::try_from(second).ok()?,
        nanos,
    )
    .ok()?;
    let value = PrimitiveDateTime::new(date, time).assume_offset(offset);
    // DateTimeOffset requires the UTC instant to stay within years 1..=9999.
    let utc_year = value.to_offset(UtcOffset::UTC).year();
    if !(1..=9999).contains(&utc_year) {
        return None;
    }
    Some(value)
}

/// An indented JSON writer producing System.Text.Json's `WriteIndented` layout
/// with the given newline (the legacy broker wrote CRLF on Windows).
pub struct IndentedWriter {
    out: String,
    newline: &'static str,
    depth: usize,
    /// Whether the current container already has an element.
    has_element: Vec<bool>,
    /// A property name was just written; the next value follows it directly.
    pending_value: bool,
}

impl IndentedWriter {
    pub fn new(newline: &'static str) -> Self {
        Self {
            out: String::with_capacity(4096),
            newline,
            depth: 0,
            has_element: Vec::new(),
            pending_value: false,
        }
    }

    pub fn finish(self) -> String {
        self.out
    }

    fn before_value(&mut self) {
        if let Some(has) = self.has_element.last_mut() {
            if *has {
                self.out.push(',');
            }
            *has = true;
            self.out.push_str(self.newline);
            for _ in 0..self.depth {
                self.out.push_str("  ");
            }
        }
    }

    /// Writes `"name": ` inside an object.
    pub fn name(&mut self, name: &str) -> &mut Self {
        self.before_value();
        write_string(&mut self.out, name);
        self.out.push_str(": ");
        // The value that follows must not emit its own separator.
        self.pending_value = true;
        self
    }

    fn value_prefix(&mut self) {
        if self.pending_value {
            self.pending_value = false;
        } else {
            self.before_value();
        }
    }

    pub fn start_object(&mut self) -> &mut Self {
        self.value_prefix();
        self.out.push('{');
        self.depth += 1;
        self.has_element.push(false);
        self
    }

    pub fn end_object(&mut self) -> &mut Self {
        self.end_container('}')
    }

    pub fn start_array(&mut self) -> &mut Self {
        self.value_prefix();
        self.out.push('[');
        self.depth += 1;
        self.has_element.push(false);
        self
    }

    pub fn end_array(&mut self) -> &mut Self {
        self.end_container(']')
    }

    fn end_container(&mut self, close: char) -> &mut Self {
        self.depth = self.depth.saturating_sub(1);
        if self.has_element.pop().unwrap_or(false) {
            self.out.push_str(self.newline);
            for _ in 0..self.depth {
                self.out.push_str("  ");
            }
        }
        self.out.push(close);
        self
    }

    pub fn string(&mut self, value: &str) -> &mut Self {
        self.value_prefix();
        write_string(&mut self.out, value);
        self
    }

    /// Writes a `DateTimeOffset` value. System.Text.Json formats these
    /// directly into the output without passing them through the encoder, so
    /// the `+` of the offset is not escaped (unlike in ordinary strings).
    pub fn timestamp(&mut self, value: OffsetDateTime) -> &mut Self {
        self.value_prefix();
        push_timestamp(&mut self.out, value);
        self
    }

    pub fn int(&mut self, value: i64) -> &mut Self {
        self.value_prefix();
        self.out.push_str(&value.to_string());
        self
    }

    pub fn bool(&mut self, value: bool) -> &mut Self {
        self.value_prefix();
        self.out.push_str(if value { "true" } else { "false" });
        self
    }

    pub fn null(&mut self) -> &mut Self {
        self.value_prefix();
        self.out.push_str("null");
        self
    }
}

/// A JSON reading error. The message is for diagnostics only.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct ReadError(pub String);

impl ReadError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

pub type ReadResult<T> = Result<T, ReadError>;

/// Case-insensitive property lookup (System.Text.Json Web defaults).
/// With several matching names the last one in map order wins.
pub fn property<'a>(object: &'a Map<String, Value>, name: &str) -> Option<&'a Value> {
    if let Some(value) = object.get(name) {
        return Some(value);
    }
    object
        .iter()
        .filter(|(key, _)| eq_ordinal_ignore_case(key, name))
        .map(|(_, value)| value)
        .next_back()
}

/// An `int` property: a JSON integer in range, or a string holding one
/// (`JsonNumberHandling.AllowReadingFromString`).
pub fn read_i64_value(value: &Value, what: &str) -> ReadResult<i64> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .ok_or_else(|| ReadError::new(format!("{what} is not an integer"))),
        Value::String(text) => text
            .parse::<i64>()
            .map_err(|_| ReadError::new(format!("{what} is not an integer"))),
        _ => Err(ReadError::new(format!("{what} is not a number"))),
    }
}

pub fn read_i32(value: &Value, what: &str) -> ReadResult<i32> {
    i32::try_from(read_i64_value(value, what)?)
        .map_err(|_| ReadError::new(format!("{what} is out of range")))
}

pub fn read_u16(value: &Value, what: &str) -> ReadResult<u16> {
    u16::try_from(read_i64_value(value, what)?)
        .map_err(|_| ReadError::new(format!("{what} is out of range")))
}

pub fn read_bool(value: &Value, what: &str) -> ReadResult<bool> {
    value
        .as_bool()
        .ok_or_else(|| ReadError::new(format!("{what} is not a boolean")))
}

/// A `string` property: a JSON string or `null`.
pub fn read_string_or_null(value: &Value, what: &str) -> ReadResult<Option<String>> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) => Ok(Some(text.clone())),
        _ => Err(ReadError::new(format!("{what} is not a string"))),
    }
}

/// A `Guid` property: the 36-character hyphenated form, either case.
pub fn read_guid(value: &Value, what: &str) -> ReadResult<uuid::Uuid> {
    let text = value
        .as_str()
        .ok_or_else(|| ReadError::new(format!("{what} is not a string")))?;
    if text.len() != 36 {
        return Err(ReadError::new(format!("{what} is not a GUID")));
    }
    uuid::Uuid::try_parse(text).map_err(|_| ReadError::new(format!("{what} is not a GUID")))
}

/// A non-nullable `DateTimeOffset` property.
pub fn read_timestamp(value: &Value, what: &str) -> ReadResult<OffsetDateTime> {
    value
        .as_str()
        .and_then(parse_timestamp)
        .ok_or_else(|| ReadError::new(format!("{what} is not a timestamp")))
}

/// A `DateTimeOffset?` property.
pub fn read_optional_timestamp(value: &Value, what: &str) -> ReadResult<Option<OffsetDateTime>> {
    match value {
        Value::Null => Ok(None),
        other => read_timestamp(other, what).map(Some),
    }
}

/// Parses UTF-8 JSON bytes, skipping a UTF-8 byte order mark.
pub fn parse_bytes(bytes: &[u8]) -> ReadResult<Value> {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    serde_json::from_slice(bytes).map_err(|error| ReadError::new(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaping_matches_control_json_fixture() {
        let mut out = String::new();
        write_string(
            &mut out,
            "Write \"failed\" <retry> & continue \u{2014} caf\u{e9}",
        );
        assert_eq!(
            out,
            r#""Write \u0022failed\u0022 \u003Cretry\u003E \u0026 continue \u2014 caf\u00E9""#
        );
        let mut out = String::new();
        write_string(&mut out, "C:\\a\n\u{1}+'`\u{7f}🚗");
        assert_eq!(
            out,
            r#""C:\\a\n\u0001\u002B\u0027\u0060\u007F\uD83D\uDE97""#
        );
    }

    #[test]
    fn timestamps_round_trip_dotnet_text() {
        for text in [
            "2026-03-01T12:00:00.1234567+00:00",
            "2026-03-02T08:30:15+02:00",
            "2026-03-05T19:45:00.5+00:00",
            "2026-03-06T00:00:00.0000001+00:00",
            "0001-01-01T00:00:00+00:00",
            "2026-03-02T08:30:15-05:30",
        ] {
            let parsed = parse_timestamp(text).expect(text);
            assert_eq!(format_timestamp(parsed), text);
        }
        assert_eq!(
            format_timestamp(parse_timestamp("2026-03-02T08:30:15Z").unwrap()),
            "2026-03-02T08:30:15+00:00"
        );
        assert_eq!(
            format_timestamp(parse_timestamp("2026-03-02").unwrap()),
            "2026-03-02T00:00:00+00:00"
        );
        assert_eq!(
            format_timestamp(parse_timestamp("2026-03-02T08:30:15.123456789+00:00").unwrap()),
            "2026-03-02T08:30:15.1234567+00:00"
        );
        assert!(parse_timestamp("2026-03-02Z").is_none());
        assert!(parse_timestamp("2026-13-02T00:00:00Z").is_none());
        assert!(parse_timestamp("0000-01-01T00:00:00Z").is_none());
        assert!(parse_timestamp("2026-03-02T08:30:15+15:00").is_none());
        assert!(parse_timestamp("not a date").is_none());
        assert_eq!(dotnet_min_timestamp().year(), 1);
    }

    #[test]
    fn indented_writer_layout() {
        let mut writer = IndentedWriter::new("\r\n");
        writer.start_object();
        writer.name("a").int(1);
        writer.name("b").start_array().end_array();
        writer.name("c").start_array();
        writer.string("x");
        writer.start_object().name("d").null().end_object();
        writer.end_array();
        writer.end_object();
        assert_eq!(
            writer.finish(),
            "{\r\n  \"a\": 1,\r\n  \"b\": [],\r\n  \"c\": [\r\n    \"x\",\r\n    {\r\n      \"d\": null\r\n    }\r\n  ]\r\n}"
        );
    }
}
