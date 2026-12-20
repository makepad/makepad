//! Worker-side adapters between UTF-8 documents and structured shell values.

use crate::{MshValue as Value, Row, RowId, RunId, TableBatch};
use makepad_strict_json::{self as json, Value as Json};
use makepad_toml_parser::{parse_toml, Toml};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Decode one complete document. Row identities belong to the importing run.
pub fn from(format: &str, bytes: &[u8], run: RunId) -> Result<Value, String> {
    let source = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    match format {
        "text" => Ok(Value::Text(source.into())),
        "csv" => read_csv(source, run),
        "json" => {
            let doc = json::parse_depth(bytes, json::TOOL_JSON_DEPTH)?;
            Ok(match doc {
                Json::Arr(items) => {
                    let values = items.into_iter().map(read_json).collect::<Vec<_>>();
                    match records(&values, run) {
                        Some(table) => Value::Table(Arc::new(table)),
                        None => Value::List(values.into()),
                    }
                }
                other => read_json(other),
            })
        }
        "toml" => {
            check_toml_depth(source)?;
            let doc = parse_toml(source).map_err(|e| e.to_string())?;
            read_toml(Toml::Table(doc.root), source)
        }
        _ => Err(format!("unknown input format '{format}'")),
    }
}

// TOML descends recursively through arrays and inline tables, then builds
// dotted keys into nested tables. Apply the same stack budget as JSON.
fn check_toml_depth(source: &str) -> Result<(), String> {
    let mut input = source.bytes().peekable();
    let mut levels = Vec::new();
    let mut depth = 0;
    while let Some(c) = input.next() {
        match c {
            b'"' | b'\'' => {
                let multiline = input.next_if_eq(&c).is_some();
                if multiline && input.next_if_eq(&c).is_none() {
                    continue; // Empty single-line string.
                }
                while let Some(ch) = input.next() {
                    if c == b'"' && ch == b'\\' {
                        input.next();
                    } else if ch == c {
                        if !multiline { break; }
                        let mut quotes = 1usize;
                        while input.next_if_eq(&c).is_some() { quotes += 1; }
                        if quotes >= 3 { break; }
                    }
                }
            }
            b'#' => {
                input.find(|&ch| ch == b'\n');
                depth = levels.last().copied().unwrap_or(0);
            }
            b'[' | b'{' => {
                depth += 1;
                levels.push(depth);
            }
            b'.' => depth += 1,
            b']' | b'}' => {
                levels.pop();
                depth = levels.last().copied().unwrap_or(0);
            }
            b',' | b'\n' => depth = levels.last().copied().unwrap_or(0),
            _ => {}
        }
        if depth > json::TOOL_JSON_DEPTH {
            return Err("TOML nesting exceeds the document stack budget".into());
        }
    }
    Ok(())
}

fn read_json(value: Json) -> Value {
    match value {
        Json::Null => Value::Null,
        Json::Bool(v) => Value::Bool(v),
        Json::Int(v) => Value::I64(v),
        Json::F64(v) => Value::F64(v),
        Json::Str(v) => Value::Text(v.into()),
        Json::Arr(items) => Value::List(items.into_iter().map(read_json).collect()),
        Json::Obj(fields) => Value::Record(fields.into_iter()
            .map(|(key, value)| (key.into(), read_json(value))).collect()),
    }
}

// Only rectangular arrays of records can become a table without inventing fields.
fn records(values: &[Value], run: RunId) -> Option<TableBatch> {
    let Value::Record(first) = values.first()? else { return None };
    let columns: Vec<_> = first.iter().map(|(name, _)| name.to_string()).collect();
    let mut rows = Vec::with_capacity(values.len());
    for (ordinal, item) in values.iter().enumerate() {
        let Value::Record(fields) = item else { return None };
        if fields.len() != columns.len() {
            return None;
        }
        let id = RowId { origin: run, ordinal: ordinal as u64 };
        let values = if fields.iter().map(|(name, _)| name.as_ref()).eq(columns.iter().map(String::as_str)) {
            fields.iter().map(|(_, v)| v.clone()).collect()
        } else {
            let map: BTreeMap<&str, &Value> = fields.iter().map(|(k, v)| (k.as_ref(), v)).collect();
            columns.iter().map(|k| map.get(k.as_str()).copied().cloned()).collect::<Option<_>>()?
        };
        rows.push(Row { id, values });
    }
    Some(TableBatch { columns, rows })
}

fn read_toml(value: Toml, source: &str) -> Result<Value, String> {
    Ok(match value {
        Toml::Str(v, _) | Toml::Date(v, _) => Value::Text(v.into()),
        Toml::Bool(v, _) => Value::Bool(v),
        Toml::Num(v, span) => {
            // Recover integers from their lexemes before f64 rounding can lose low bits.
            let raw = source.get(span.start..span.end()).ok_or("invalid TOML span")?.replace('_', "");
            let number = match raw.get(..2) {
                Some("0b") => u64::from_str_radix(&raw[2..], 2),
                Some("0o") => u64::from_str_radix(&raw[2..], 8),
                Some("0x") => u64::from_str_radix(&raw[2..], 16),
                _ if raw.contains(['.', 'e', 'E']) || !v.is_finite() => return Ok(Value::F64(v)),
                _ if raw.starts_with('-') => return raw.parse::<i64>().map(Value::I64)
                    .map_err(|_| "TOML integer out of range".to_string()),
                _ => raw.parse::<u64>(),
            }.map_err(|_| "TOML integer out of range")?;
            i64::try_from(number).map_or(Value::U64(number), Value::I64)
        }
        Toml::Table(table) => {
            let mut fields = Vec::with_capacity(table.len());
            for (key, value) in table {
                fields.push((key.into(), read_toml(value, source)?));
            }
            Value::Record(fields.into())
        }
        Toml::Array(items) => Value::List(items.into_iter()
            .map(|v| read_toml(v, source)).collect::<Result<_, _>>()?),
        Toml::ArrayOfTables(items) => Value::List(items.into_iter()
            .map(|v| read_toml(Toml::Table(v), source)).collect::<Result<_, _>>()?),
    })
}

// Infer only unquoted scalars. Leading zeros, oversized integers and quoted
// numerals can represent identifiers and must survive the round trip as text.
fn csv_scalar(cell: &str) -> Option<Value> {
    match cell {
        "" => Some(Value::Null),
        "true" => Some(Value::Bool(true)),
        "false" => Some(Value::Bool(false)),
        _ => {
            let digits = cell.strip_prefix('-').unwrap_or(cell);
            if digits.starts_with('0') && digits.as_bytes().get(1).is_some_and(u8::is_ascii_digit) {
                return None;
            }
            if cell.contains(['.', 'e', 'E']) {
                return cell.parse::<f64>().ok().filter(|v| v.is_finite()).map(Value::F64);
            }
            cell.parse::<i64>().ok().map(Value::I64)
                .or_else(|| cell.parse::<u64>().ok().map(Value::U64))
        }
    }
}

fn read_csv(source: &str, run: RunId) -> Result<Value, String> {
    let mut input = source.trim_start_matches('\u{feff}').chars().peekable();
    let mut columns = Vec::new();
    let mut rows = Vec::new();
    while input.peek().is_some() {
        let header = columns.is_empty();
        let mut values = Vec::with_capacity(columns.len());
        loop {
            let mut field = String::new();
            let quoted = input.next_if_eq(&'"').is_some();
            if quoted {
                loop {
                    let c = input.next().ok_or("unterminated quoted CSV field")?;
                    if c == '"' && input.next_if_eq(&'"').is_none() {
                        break;
                    }
                    field.push(c);
                }
            } else {
                while let Some(c) = input.next_if(|c| !matches!(*c, ',' | '\r' | '\n' | '"')) {
                    field.push(c);
                }
            }
            if header {
                columns.push(field);
            } else {
                let inferred = if quoted { None } else { csv_scalar(&field) };
                values.push(inferred.unwrap_or_else(|| Value::Text(field.into())));
            }
            match input.next() {
                Some(',') => continue,
                Some('\r') => { input.next_if_eq(&'\n'); }
                Some('\n') | None => {}
                _ => return Err(format!("unexpected character in CSV record {}", rows.len() + 1)),
            }
            break;
        }
        if header {
            if columns.iter().any(String::is_empty) || columns.iter().collect::<BTreeSet<_>>().len() != columns.len() {
                return Err("CSV requires distinct, nonempty column names".into());
            }
        } else {
            if values.len() != columns.len() {
                return Err(format!("CSV record {} has {} fields, expected {}",
                    rows.len() + 2, values.len(), columns.len()));
            }
            let id = RowId { origin: run, ordinal: rows.len() as u64 };
            rows.push(Row { id, values });
        }
    }
    Ok(Value::Table(Arc::new(TableBatch { columns, rows })))
}

/// Encode a pipeline result. Text and UTF-8 byte values keep their final newline state.
pub fn to(format: &str, value: &Value) -> Result<Vec<u8>, String> {
    let mut out = String::new();
    match format {
        "text" => match value {
            Value::Bytes(bytes) => return std::str::from_utf8(bytes)
                .map(|_| bytes.to_vec()).map_err(|e| e.to_string()),
            Value::Table(table) => write_table(&mut out, table, '\t')?,
            Value::Record(fields) => {
                for (name, value) in fields.iter() {
                    out.push_str(name);
                    out.push('\t');
                    write_cell(&mut out, value, '\t')?;
                    out.push('\n');
                }
            }
            Value::List(items) => {
                for item in items.iter() {
                    write_cell(&mut out, item, '\t')?;
                    out.push('\n');
                }
            }
            _ => out = value.scalar_text()?,
        }
        "csv" => match value {
            Value::Table(table) => write_table(&mut out, table, ',')?,
            Value::Record(fields) => {
                for (i, (name, _)) in fields.iter().enumerate() {
                    if i > 0 { out.push(','); }
                    write_field(&mut out, name, ',', false);
                }
                out.push('\n');
                for (i, (_, value)) in fields.iter().enumerate() {
                    if i > 0 { out.push(','); }
                    write_cell(&mut out, value, ',')?;
                }
                out.push('\n');
            }
            _ => return Err("to csv expects a table or record".into()),
        }
        "json" => Syntax::Json.write(&mut out, value)?,
        "toml" => match value {
            Value::Record(fields) => {
                for (name, value) in fields.iter() {
                    Syntax::Toml.key(&mut out, name);
                    Syntax::Toml.write(&mut out, value)?;
                    out.push('\n');
                }
            }
            Value::Table(_) => {
                out.push_str("rows = ");
                Syntax::Toml.write(&mut out, value)?;
                out.push('\n');
            }
            _ => return Err("to toml expects a record or table".into()),
        }
        _ => return Err(format!("unknown output format '{format}'")),
    }
    Ok(out.into_bytes())
}

fn write_table(out: &mut String, table: &TableBatch, separator: char) -> Result<(), String> {
    if table.columns.is_empty() && table.rows.is_empty() {
        return Ok(());
    }
    for (i, name) in table.columns.iter().enumerate() {
        if i > 0 { out.push(separator); }
        write_field(out, name, separator, false);
    }
    out.push('\n');
    for row in &table.rows {
        if row.values.len() != table.columns.len() {
            return Err("table row does not match columns".into());
        }
        write_row(out, row, separator)?;
    }
    Ok(())
}

pub(crate) fn write_row(out: &mut String, row: &Row, separator: char) -> Result<(), String> {
    for (i, value) in row.values.iter().enumerate() {
        if i > 0 { out.push(separator); }
        write_cell(out, value, separator)?;
    }
    out.push('\n');
    Ok(())
}

fn write_cell(out: &mut String, value: &Value, separator: char) -> Result<(), String> {
    if matches!(value, Value::Null | Value::Unit) {
        return Ok(());
    }
    let text = match value {
        Value::List(_) | Value::Record(_) | Value::Table(_) => {
            let mut encoded = String::new();
            Syntax::Json.write(&mut encoded, value)?;
            encoded
        }
        Value::F64(v) => format!("{v:?}"),
        _ => value.scalar_text()?,
    };
    let quote = separator == ',' && matches!(value, Value::Text(_) | Value::Path(_))
        && csv_scalar(&text).is_some();
    write_field(out, &text, separator, quote);
    Ok(())
}

fn write_field(out: &mut String, field: &str, separator: char, quote: bool) {
    if quote || field.contains([separator, '"', '\n', '\r']) {
        out.push('"');
        for c in field.chars() {
            if c == '"' { out.push('"'); }
            out.push(c);
        }
        out.push('"');
    } else {
        out.push_str(field);
    }
}

/// JSON strings also encode TOML basic strings, except for DEL.
#[derive(Clone, Copy)]
enum Syntax {
    Json,
    Toml,
}

impl Syntax {
    fn string(self, out: &mut String, value: &str) {
        let start = out.len();
        Json::Str(value.to_owned()).write_into(out);
        if matches!(self, Self::Toml) && value.contains('\u{7f}') {
            let quoted = out.split_off(start);
            out.push_str(&quoted.replace('\u{7f}', "\\u007f"));
        }
    }

    fn key(self, out: &mut String, name: &str) {
        self.string(out, name);
        out.push_str(match self { Self::Json => ":", Self::Toml => " = " });
    }

    fn write(self, out: &mut String, value: &Value) -> Result<(), String> {
        match value {
            Value::Null | Value::Unit if matches!(self, Self::Toml) => return Err("TOML has no null value".into()),
            Value::Null | Value::Unit => out.push_str("null"),
            Value::Bool(v) => out.push_str(if *v { "true" } else { "false" }),
            Value::I64(v) => out.push_str(&v.to_string()),
            Value::U64(v) => out.push_str(&v.to_string()),
            Value::F64(v) if v.is_finite() => out.push_str(&format!("{v:?}")),
            Value::F64(v) if matches!(self, Self::Toml) => out.push_str(&v.to_string().to_ascii_lowercase()),
            Value::F64(_) => return Err("JSON requires a finite number".into()),
            Value::Text(v) => self.string(out, v),
            Value::Bytes(bytes) => self.string(out, std::str::from_utf8(bytes).map_err(|e| e.to_string())?),
            Value::Path(_) => self.string(out, &value.scalar_text()?),
            Value::List(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 { out.push(','); }
                    self.write(out, item)?;
                }
                out.push(']');
            }
            Value::Record(fields) => {
                out.push('{');
                for (i, (name, value)) in fields.iter().enumerate() {
                    if i > 0 { out.push(','); }
                    self.key(out, name);
                    self.write(out, value)?;
                }
                out.push('}');
            }
            Value::Table(table) => {
                out.push('[');
                for (i, row) in table.rows.iter().enumerate() {
                    if row.values.len() != table.columns.len() {
                        return Err("table row does not match columns".into());
                    }
                    if i > 0 { out.push(','); }
                    out.push('{');
                    for (j, (name, value)) in table.columns.iter().zip(&row.values).enumerate() {
                        if j > 0 { out.push(','); }
                        self.key(out, name);
                        self.write(out, value)?;
                    }
                    out.push('}');
                }
                out.push(']');
            }
            Value::Artifact(_) => return Err("select an artifact field before encoding".into()),
        }
        Ok(())
    }
}
