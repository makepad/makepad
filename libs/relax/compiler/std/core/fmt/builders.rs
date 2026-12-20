//! debug_struct / debug_tuple / debug_list / debug_set / debug_map, with `{:#?}` pretty
//! printing through a PadAdapter, as in real core.

use super::{Debug, Formatter, Result, Write};

struct PadState {
    on_newline: bool,
}

/// Indents everything written through it by four spaces after each newline.
struct PadAdapter<'a, 'b> {
    buf: &'a mut (dyn Write + 'b),
    state: &'a mut PadState,
}

impl<'a, 'b> Write for PadAdapter<'a, 'b> {
    fn write_str(&mut self, s: &str) -> Result {
        let bytes = s.as_bytes();
        let mut start = 0;
        while start < bytes.len() {
            let mut end = start + 1;
            while end < bytes.len() && bytes[end - 1] != b'\n' {
                end += 1;
            }
            if self.state.on_newline {
                self.buf.write_str("    ")?;
            }
            self.state.on_newline = bytes[end - 1] == b'\n';
            self.buf.write_str(&s[start..end])?;
            start = end;
        }
        Ok(())
    }
    fn write_char(&mut self, c: char) -> Result {
        if self.state.on_newline {
            self.buf.write_str("    ")?;
        }
        self.state.on_newline = c == '\n';
        self.buf.write_char(c)
    }
}

#[derive(Copy, Clone)]
enum Field<'a> {
    Named(&'a str),
    Tuple,
    Entry,
    Key,
    Value,
}

impl Field<'_> {
    fn write(self, fmt: &mut Formatter<'_>, first: bool, value: &dyn Debug, state: &mut PadState) -> Result {
        let pretty = fmt.alternate();
        // A map value continues its key's line, including the indentation state.
        if !matches!(self, Field::Value) {
            if first {
                let prefix = match self {
                    Field::Named(_) => if pretty { " {\n" } else { " { " },
                    Field::Tuple => if pretty { "(\n" } else { "(" },
                    _ => if pretty { "\n" } else { "" },
                };
                if !prefix.is_empty() {
                    fmt.write_str(prefix)?;
                }
            } else if !pretty {
                fmt.write_str(", ")?;
            }
            state.on_newline = true;
        }

        if pretty {
            let mut pad = PadAdapter { buf: &mut *fmt.buf, state };
            let mut sub = Formatter { buf: &mut pad, ..*fmt };
            self.write_value(&mut sub, value, true)
        } else {
            self.write_value(fmt, value, false)
        }
    }

    fn write_value(self, fmt: &mut Formatter<'_>, value: &dyn Debug, pretty: bool) -> Result {
        if let Field::Named(name) = self {
            fmt.write_str(name)?;
            fmt.write_str(": ")?;
        }
        value.fmt(fmt)?;
        if matches!(self, Field::Key) {
            fmt.write_str(": ")
        } else if pretty {
            fmt.write_str(",\n")
        } else {
            Ok(())
        }
    }
}

fn pretty_rest(fmt: &mut Formatter<'_>, close: &str) -> Result {
    fmt.write_str("    ")?;
    fmt.write_str("..\n")?;
    fmt.write_str(close)
}

fn non_exhaustive(fmt: &mut Formatter<'_>, has_fields: bool, empty: &str, plain: &str, close: &str) -> Result {
    if !has_fields {
        fmt.write_str(empty)
    } else if fmt.alternate() {
        pretty_rest(fmt, close)
    } else {
        fmt.write_str(plain)
    }
}

// ---------------------------------------------------------------- DebugStruct

pub struct DebugStruct<'a, 'b: 'a> {
    fmt: &'a mut Formatter<'b>,
    result: Result,
    has_fields: bool,
}

pub(super) fn debug_struct_new<'a, 'b>(fmt: &'a mut Formatter<'b>, name: &str) -> DebugStruct<'a, 'b> {
    let result = fmt.write_str(name);
    DebugStruct { fmt, result, has_fields: false }
}

impl<'a, 'b: 'a> DebugStruct<'a, 'b> {
    pub fn field(&mut self, name: &str, value: &dyn Debug) -> &mut DebugStruct<'a, 'b> {
        if self.result.is_ok() {
            let mut state = PadState { on_newline: true };
            self.result = Field::Named(name).write(self.fmt, !self.has_fields, value, &mut state);
        }
        self.has_fields = true;
        self
    }

    pub fn finish_non_exhaustive(&mut self) -> Result {
        if self.result.is_ok() {
            self.result = non_exhaustive(self.fmt, self.has_fields, " { .. }", ", .. }", "}");
        }
        self.result
    }

    pub fn finish(&mut self) -> Result {
        if self.has_fields && self.result.is_ok() {
            self.result = if self.fmt.alternate() { self.fmt.write_str("}") } else { self.fmt.write_str(" }") };
        }
        self.result
    }
}

// ---------------------------------------------------------------- DebugTuple

pub struct DebugTuple<'a, 'b: 'a> {
    fmt: &'a mut Formatter<'b>,
    result: Result,
    fields: usize,
    empty_name: bool,
}

pub(super) fn debug_tuple_new<'a, 'b>(fmt: &'a mut Formatter<'b>, name: &str) -> DebugTuple<'a, 'b> {
    let result = fmt.write_str(name);
    DebugTuple { fmt, result, fields: 0, empty_name: name.is_empty() }
}

impl<'a, 'b: 'a> DebugTuple<'a, 'b> {
    pub fn field(&mut self, value: &dyn Debug) -> &mut DebugTuple<'a, 'b> {
        if self.result.is_ok() {
            let mut state = PadState { on_newline: true };
            self.result = Field::Tuple.write(self.fmt, self.fields == 0, value, &mut state);
        }
        self.fields += 1;
        self
    }

    pub fn finish_non_exhaustive(&mut self) -> Result {
        if self.result.is_ok() {
            self.result = non_exhaustive(self.fmt, self.fields > 0, "(..)", ", ..)", ")");
        }
        self.result
    }

    pub fn finish(&mut self) -> Result {
        if self.fields > 0 && self.result.is_ok() {
            if self.fields == 1 && self.empty_name && !self.fmt.alternate() {
                self.result = self.fmt.write_str(",");
                if self.result.is_err() {
                    return self.result;
                }
            }
            self.result = self.fmt.write_str(")");
        }
        self.result
    }
}

// ---------------------------------------------------------------- list / set

struct DebugInner<'a, 'b: 'a> {
    fmt: &'a mut Formatter<'b>,
    result: Result,
    has_fields: bool,
}

impl<'a, 'b: 'a> DebugInner<'a, 'b> {
    fn entry(&mut self, entry: &dyn Debug) {
        if self.result.is_ok() {
            let mut state = PadState { on_newline: true };
            self.result = Field::Entry.write(self.fmt, !self.has_fields, entry, &mut state);
        }
        self.has_fields = true;
    }

    fn finish(&mut self, close: &str, exhaustive: bool) -> Result {
        if self.result.is_ok() && !exhaustive {
            if self.has_fields && self.fmt.alternate() {
                self.result = pretty_rest(self.fmt, close);
                return self.result;
            }
            self.result = self.fmt.write_str(if self.has_fields { ", .." } else { ".." });
        }
        if self.result.is_ok() {
            self.result = self.fmt.write_str(close);
        }
        self.result
    }
}

pub struct DebugSet<'a, 'b: 'a> {
    inner: DebugInner<'a, 'b>,
}

pub(super) fn debug_set_new<'a, 'b>(fmt: &'a mut Formatter<'b>) -> DebugSet<'a, 'b> {
    let result = fmt.write_str("{");
    DebugSet { inner: DebugInner { fmt, result, has_fields: false } }
}

impl<'a, 'b: 'a> DebugSet<'a, 'b> {
    pub fn entry(&mut self, entry: &dyn Debug) -> &mut DebugSet<'a, 'b> {
        self.inner.entry(entry);
        self
    }
    pub fn entries<D: Debug, I: IntoIterator<Item = D>>(&mut self, entries: I) -> &mut DebugSet<'a, 'b> {
        for entry in entries {
            self.inner.entry(&entry);
        }
        self
    }
    pub fn finish_non_exhaustive(&mut self) -> Result {
        self.inner.finish("}", false)
    }
    pub fn finish(&mut self) -> Result {
        self.inner.finish("}", true)
    }
}

pub struct DebugList<'a, 'b: 'a> {
    inner: DebugInner<'a, 'b>,
}

pub(super) fn debug_list_new<'a, 'b>(fmt: &'a mut Formatter<'b>) -> DebugList<'a, 'b> {
    let result = fmt.write_str("[");
    DebugList { inner: DebugInner { fmt, result, has_fields: false } }
}

impl<'a, 'b: 'a> DebugList<'a, 'b> {
    pub fn entry(&mut self, entry: &dyn Debug) -> &mut DebugList<'a, 'b> {
        self.inner.entry(entry);
        self
    }
    pub fn entries<D: Debug, I: IntoIterator<Item = D>>(&mut self, entries: I) -> &mut DebugList<'a, 'b> {
        for entry in entries {
            self.inner.entry(&entry);
        }
        self
    }
    pub fn finish_non_exhaustive(&mut self) -> Result {
        self.inner.finish("]", false)
    }
    pub fn finish(&mut self) -> Result {
        self.inner.finish("]", true)
    }
}

// ---------------------------------------------------------------- map

pub struct DebugMap<'a, 'b: 'a> {
    fmt: &'a mut Formatter<'b>,
    result: Result,
    has_fields: bool,
    has_key: bool,
    /// pad state shared by a pretty key and its value
    state: PadState,
}

pub(super) fn debug_map_new<'a, 'b>(fmt: &'a mut Formatter<'b>) -> DebugMap<'a, 'b> {
    let result = fmt.write_str("{");
    DebugMap { fmt, result, has_fields: false, has_key: false, state: PadState { on_newline: true } }
}

impl<'a, 'b: 'a> DebugMap<'a, 'b> {
    pub fn entry(&mut self, key: &dyn Debug, value: &dyn Debug) -> &mut DebugMap<'a, 'b> {
        self.key(key);
        self.value(value);
        self
    }

    pub fn key(&mut self, key: &dyn Debug) -> &mut DebugMap<'a, 'b> {
        if self.result.is_ok() {
            if self.has_key {
                crate::panicking::panic_str("attempted to begin a new map entry without completing the previous one");
            }
            self.result = Field::Key.write(self.fmt, !self.has_fields, key, &mut self.state);
            if self.result.is_ok() {
                self.has_key = true;
            }
        }
        self
    }

    pub fn value(&mut self, value: &dyn Debug) -> &mut DebugMap<'a, 'b> {
        if self.result.is_ok() {
            if !self.has_key {
                crate::panicking::panic_str("attempted to format a map value before its key");
            }
            self.result = Field::Value.write(self.fmt, false, value, &mut self.state);
            self.has_key = false;
        }
        self.has_fields = true;
        self
    }

    pub fn entries<K: Debug, V: Debug, I: IntoIterator<Item = (K, V)>>(&mut self, entries: I) -> &mut DebugMap<'a, 'b> {
        for (k, v) in entries {
            self.entry(&k, &v);
        }
        self
    }

    pub fn finish_non_exhaustive(&mut self) -> Result {
        if self.result.is_ok() {
            self.result = non_exhaustive(self.fmt, self.has_fields, "..}", ", ..}", "}");
        }
        self.result
    }

    pub fn finish(&mut self) -> Result {
        if self.result.is_ok() {
            if self.has_key {
                crate::panicking::panic_str("attempted to finish a map with a partial entry");
            }
            self.result = self.fmt.write_str("}");
        }
        self.result
    }
}
