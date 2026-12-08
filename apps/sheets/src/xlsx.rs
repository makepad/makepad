//! SpreadsheetML package I/O. ZIP parts are validated before any XML is interpreted.
use crate::formula::{self, ErrKind, Value};
use crate::sheet::{self, CellFormat, CellHyperlink, HAlign, NumFormat, Pos, Sheet, Workbook};
use makepad_zip_file::{zip_read_central_directory, ZipError, ZipMethod, ZipWriter};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::{Cursor, Read, Seek};
use std::path::Path;

pub const MAX_XLSX_MEMBERS: usize = 256;
pub const MAX_XLSX_MEMBER_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_XLSX_TOTAL_BYTES: usize = 96 * 1024 * 1024;
const MAIN: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const PACKAGE: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
const TYPES: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.";
const DECL: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkbookMeta {
    pub title: String,
    pub subject: String,
    pub creator: String,
    pub description: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum XlsxError {
    Zip(String),
    Xml(String),
    LimitExceeded(String),
    Io(String),
}

impl std::fmt::Display for XlsxError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Zip(s) | Self::Xml(s) | Self::LimitExceeded(s) | Self::Io(s) => f.write_str(s),
        }
    }
}
impl std::error::Error for XlsxError {}
type Result<T> = std::result::Result<T, XlsxError>;
fn xml(message: &str) -> XlsxError {
    XlsxError::Xml(message.into())
}
fn limit(message: &str) -> XlsxError {
    XlsxError::LimitExceeded(message.into())
}

fn legal(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r') || c >= ' ' && c != '\u{fffe}' && c != '\u{ffff}'
}

fn escape(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars().filter(|c| legal(*c)) {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

fn escape_code(s: &str) -> Option<u16> {
    let bytes = s.as_bytes().get(..7)?;
    if !bytes.starts_with(b"_x")
        || bytes[6] != b'_'
        || !bytes[2..6].iter().all(u8::is_ascii_hexdigit)
    {
        return None;
    }
    u16::from_str_radix(&s[2..6], 16).ok()
}

// ST_Xstring escapes literal escape-looking text by encoding its initial underscore.
fn encode_string(text: &str) -> String {
    let mut out = String::new();
    for (i, c) in text.char_indices() {
        if c == '_' && escape_code(&text[i..]).is_some() {
            out.push_str("_x005F_");
        } else {
            out.push(c);
        }
    }
    escape(&out)
}
fn decode_string(mut text: &str) -> String {
    let mut out = String::new();
    while let Some(idx) = text.find("_x") {
        out.push_str(&text[..idx]);
        text = &text[idx..];
        if let Some(unit) = escape_code(text) {
            text = &text[7..];
            if (0xd800..=0xdbff).contains(&unit) {
                if let Some(low @ 0xdc00..=0xdfff) = escape_code(text) {
                    let code = 0x10000 + (((unit - 0xd800) as u32) << 10) + (low - 0xdc00) as u32;
                    out.push(char::from_u32(code).unwrap());
                    text = &text[7..];
                    continue;
                }
            }
            out.push(char::from_u32(unit as u32).unwrap_or(char::REPLACEMENT_CHARACTER));
        } else {
            out.push('_');
            text = &text[1..];
        }
    }
    out.push_str(text);
    out
}
fn entities(mut s: &str) -> Result<String> {
    let mut out = String::new();
    while let Some(i) = s.find('&') {
        out.push_str(&s[..i]);
        let (entity, rest) = s[i + 1..]
            .split_once(';')
            .ok_or_else(|| xml("unterminated entity"))?;
        let ch = match entity {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            e => {
                let code = if let Some(hex) = e.strip_prefix("#x") {
                    u32::from_str_radix(hex, 16).ok()
                } else {
                    e.strip_prefix('#').and_then(|d| d.parse().ok())
                };
                code.and_then(char::from_u32)
                    .filter(|c| legal(*c))
                    .ok_or_else(|| xml("invalid XML entity"))?
            }
        };
        out.push(ch);
        s = rest;
    }
    out.push_str(s);
    Ok(out)
}

#[derive(Default)]
struct Tag<'a> {
    name: &'a str,
    attrs: Vec<(&'a str, String)>,
}
impl Tag<'_> {
    fn attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| local(k) == key)
            .map(|(_, v)| v.as_str())
    }
    fn required(&self, key: &str) -> Result<&str> {
        self.attr(key)
            .ok_or_else(|| xml(&format!("{} needs {key}", self.name)))
    }
    fn index(&self, key: &str) -> Result<usize> {
        self.required(key)?.parse().map_err(|_| xml(key))
    }
}
fn local(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}
enum Event<'a> {
    Start(Tag<'a>),
    End(&'a str),
    Text(String),
}
struct XmlReader<'a> {
    input: &'a str,
    stack: Vec<&'a str>,
    pending: bool,
    root_seen: bool,
    root_name: &'static str,
}
impl<'a> XmlReader<'a> {
    fn new(input: &'a [u8], root_name: &'static str) -> Result<Self> {
        let input = std::str::from_utf8(input).map_err(|_| xml("XML is not UTF-8"))?;
        Ok(Self {
            input: input.trim_start_matches('\u{feff}'),
            stack: Vec::new(),
            pending: false,
            root_seen: false,
            root_name,
        })
    }
    fn through(&mut self, until: &str) -> Result<&'a str> {
        let (before, after) = self
            .input
            .split_once(until)
            .ok_or_else(|| xml("unterminated XML construct"))?;
        self.input = after;
        Ok(before)
    }
    fn next(&mut self) -> Result<Option<Event<'a>>> {
        if self.pending {
            self.pending = false;
            return Ok(Some(Event::End(local(self.stack.pop().unwrap()))));
        }
        loop {
            let s = self.input;
            if s.is_empty() {
                if !self.stack.is_empty() || !self.root_seen {
                    return Err(xml("incomplete XML document"));
                }
                return Ok(None);
            }
            if s.starts_with("<?") {
                self.through("?>")?;
                continue;
            }
            if s.starts_with("<!--") {
                self.through("-->")?;
                continue;
            }
            if let Some(rest) = s.strip_prefix("<![CDATA[") {
                if self.stack.is_empty() {
                    return Err(xml("CDATA outside root"));
                }
                self.input = rest;
                return Ok(Some(Event::Text(self.through("]]>")?.into())));
            }
            if s.starts_with("<!") {
                return Err(xml("unsupported XML declaration"));
            }
            if let Some(rest) = s.strip_prefix("</") {
                self.input = rest;
                let name = self.through(">")?.trim();
                if self.stack.pop() != Some(name) {
                    return Err(xml("mismatched closing tag"));
                }
                return Ok(Some(Event::End(local(name))));
            }
            if let Some(rest) = s.strip_prefix('<') {
                let end = rest
                    .find(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
                    .ok_or_else(|| xml("unterminated tag"))?;
                let name = &rest[..end];
                if name.is_empty() {
                    return Err(xml("empty tag name"));
                }
                let mut tag = Tag {
                    name: local(name),
                    attrs: Vec::new(),
                };
                self.input = &rest[end..];
                loop {
                    self.input = self.input.trim_start();
                    if let Some(rest) = self.input.strip_prefix("/>") {
                        self.input = rest;
                        self.pending = true;
                        break;
                    }
                    if let Some(rest) = self.input.strip_prefix('>') {
                        self.input = rest;
                        break;
                    }
                    let (key, tail) = self
                        .input
                        .split_once('=')
                        .ok_or_else(|| xml("expected attribute"))?;
                    let key = key.trim_end();
                    if key.is_empty()
                        || key.contains(|c: char| c.is_whitespace() || "<>/\"'".contains(c))
                    {
                        return Err(xml("invalid attribute"));
                    }
                    let tail = tail.trim_start();
                    let quote = tail
                        .chars()
                        .next()
                        .filter(|q| matches!(q, '"' | '\''))
                        .ok_or_else(|| xml("unquoted attribute"))?;
                    let (value, rest) = tail[1..]
                        .split_once(quote)
                        .ok_or_else(|| xml("unterminated attribute"))?;
                    tag.attrs.push((key, entities(value)?));
                    self.input = rest;
                }
                if self.stack.is_empty() {
                    if self.root_seen || tag.name != self.root_name {
                        return Err(xml("unexpected XML root"));
                    }
                    self.root_seen = true;
                }
                self.stack.push(name);
                return Ok(Some(Event::Start(tag)));
            }
            let end = s.find('<').unwrap_or(s.len());
            self.input = &s[end..];
            let text = &s[..end];
            if self.stack.is_empty() {
                if text.trim().is_empty() {
                    continue;
                }
                return Err(xml("text outside root"));
            }
            return Ok(Some(Event::Text(entities(text)?)));
        }
    }
}

fn name_for_sheet(name: &str, used: &mut HashSet<String>) -> String {
    let clean: String = name
        .chars()
        .filter(|c| legal(*c))
        .map(|c| if "\\/?*[]:".contains(c) { '_' } else { c })
        .collect();
    let clean = clean.trim_matches('\'').trim();
    let base = if clean.is_empty() { "Sheet" } else { clean };
    for n in 1usize.. {
        let suffix = if n == 1 {
            String::new()
        } else {
            format!(" ({n})")
        };
        let mut room = 31 - suffix.len();
        let mut candidate: String = base
            .chars()
            .take_while(|c| {
                if room < c.len_utf16() {
                    return false;
                }
                room -= c.len_utf16();
                true
            })
            .collect();
        candidate.truncate(candidate.trim_end_matches('\'').len());
        candidate.push_str(&suffix);
        if used.insert(candidate.to_lowercase()) {
            return candidate;
        }
    }
    unreachable!()
}

fn num_id(fmt: NumFormat) -> usize {
    match fmt {
        NumFormat::General => 0,
        NumFormat::Fixed2 => 2,
        NumFormat::Thousands => 4,
        NumFormat::CurrencyUsd => 164,
        NumFormat::CurrencyEur => 165,
        NumFormat::CurrencyGbp => 166,
        NumFormat::IsoDate => 167,
        NumFormat::Percent => 168,
    }
}
type Style = (CellFormat, bool);
fn styles_xml(styles: &[Style]) -> String {
    let mut out = format!(r#"<styleSheet xmlns="{MAIN}"><numFmts count="5">"#);
    for (i, code) in ["$#,##0.00", "€#,##0.00", "£#,##0.00", "yyyy-mm-dd", "0.0%"]
        .iter()
        .enumerate()
    {
        write!(
            out,
            r#"<numFmt numFmtId="{}" formatCode="{code}"/>"#,
            164 + i
        )
        .unwrap();
    }
    out.push_str(r#"</numFmts><fonts count="8">"#);
    for i in 0..8 {
        out.push_str("<font>");
        if i & 1 != 0 {
            out.push_str("<b/>");
        }
        if i & 2 != 0 {
            out.push_str("<i/>");
        }
        if i & 4 != 0 {
            out.push_str(r#"<u/><color rgb="FF0563C1"/>"#);
        }
        out.push_str(r#"<sz val="11"/><name val="Calibri"/></font>"#);
    }
    out.push_str(r#"</fonts><fills count="2"><fill><patternFill patternType="none"/></fill><fill><patternFill patternType="gray125"/></fill></fills><borders count="1"><border/></borders><cellStyleXfs count="1"><xf numFmtId="0" fontId="0" fillId="0" borderId="0"/></cellStyleXfs>"#);
    write!(out, r#"<cellXfs count="{}">"#, styles.len()).unwrap();
    for (fmt, link) in styles {
        let font = usize::from(fmt.bold) + 2 * usize::from(fmt.italic) + 4 * usize::from(*link);
        write!(out, r#"<xf numFmtId="{}" fontId="{font}" fillId="0" borderId="0" xfId="0" applyFont="1" applyNumberFormat="1""#, num_id(fmt.num)).unwrap();
        let align = match fmt.align {
            HAlign::Auto => {
                out.push_str("/>");
                continue;
            }
            HAlign::Left => "left",
            HAlign::Right => "right",
            HAlign::Center => "center",
        };
        write!(
            out,
            r#" applyAlignment="1"><alignment horizontal="{align}"/></xf>"#
        )
        .unwrap();
    }
    out.push_str(r#"</cellXfs><cellStyles count="1"><cellStyle name="Normal" xfId="0" builtinId="0"/></cellStyles></styleSheet>"#);
    out
}
struct Table<T> {
    entries: Vec<T>,
    ids: HashMap<T, usize>,
}
impl<T: Eq + std::hash::Hash + Clone> Table<T> {
    fn new() -> Self {
        Self {
            entries: Vec::new(),
            ids: HashMap::new(),
        }
    }
    fn intern(&mut self, val: T) -> usize {
        *self.ids.entry(val.clone()).or_insert_with(|| {
            self.entries.push(val);
            self.entries.len() - 1
        })
    }
}
fn relationships() -> String {
    format!(r#"<Relationships xmlns="{PACKAGE}">"#)
}
fn relation(out: &mut String, id: usize, kind: &str, target: &str, external: bool) {
    let mode = if external {
        r#" TargetMode="External""#
    } else {
        ""
    };
    write!(
        out,
        r#"<Relationship Id="rId{id}" Type="{kind}" Target="{}"{mode}/>"#,
        escape(target)
    )
    .unwrap();
}
fn value_xml(value: &Value) -> (&'static str, String) {
    match value {
        Value::Text(t) => ("str", encode_string(t)),
        Value::Num(n) => ("n", n.to_string()),
        Value::Bool(b) => ("b", u8::from(*b).to_string()),
        Value::Err(e) => (
            "e",
            match e {
                ErrKind::Circ | ErrKind::Parse => "#VALUE!",
                _ => e.text(),
            }
            .into(),
        ),
        Value::Empty => ("n", String::new()),
    }
}
const ROW_LIMIT: usize = 1_048_576;
const COL_LIMIT: usize = 16_384;
fn worksheet(
    sheet: &Sheet,
    styles: &mut Table<Style>,
    strings: &mut Table<String>,
    count: &mut usize,
) -> Result<(String, Option<String>)> {
    let mut cells: Vec<_> = sheet.cells_iter().collect();
    cells.sort_unstable_by_key(|(p, _)| *p);
    let mut low = (usize::MAX, usize::MAX);
    let mut high = (0, 0);
    for &((r, c), _) in &cells {
        if r >= ROW_LIMIT || c >= COL_LIMIT {
            return Err(limit("cell outside Excel grid"));
        }
        low = (low.0.min(r), low.1.min(c));
        high = (high.0.max(r), high.1.max(c));
    }
    let dimension = if cells.is_empty() {
        "A1".into()
    } else {
        format!("{}:{}", sheet::pos_name(low), sheet::pos_name(high))
    };
    let mut out =
        format!(r#"<worksheet xmlns="{MAIN}" xmlns:r="{REL}"><dimension ref="{dimension}"/>"#);
    if !sheet.col_widths.is_empty() {
        out.push_str("<cols>");
        let mut widths: Vec<_> = sheet.col_widths.iter().collect();
        widths.sort_unstable_by_key(|(&c, _)| c);
        for (&col, &px) in widths {
            if col >= COL_LIMIT || !px.is_finite() {
                return Err(xml("invalid column width"));
            }
            write!(
                out,
                r#"<col min="{i}" max="{i}" width="{w}" customWidth="1"/>"#,
                i = col + 1,
                w = (px / 7.0).clamp(4.0, 255.0)
            )
            .unwrap();
        }
        out.push_str("</cols>");
    }
    out.push_str("<sheetData>");
    let mut row = None;
    let mut links = String::new();
    let mut rels = relationships();
    let mut link_id = 0;
    for (pos, cell) in cells {
        if row != Some(pos.0) {
            if row.is_some() {
                out.push_str("</row>");
            }
            write!(out, r#"<row r="{}">"#, pos.0 + 1).unwrap();
            row = Some(pos.0);
        }
        let addr = sheet::pos_name(pos);
        let style = styles.intern((cell.format.clone(), cell.hyperlink.is_some()));
        write!(out, r#"<c r="{addr}" s="{style}""#).unwrap();
        if cell.ast.is_some() {
            let (ty, v) = value_xml(&sheet.value(pos));
            write!(
                out,
                r#" t="{ty}"><f>{}</f><v>{v}</v></c>"#,
                escape(cell.input.strip_prefix('=').unwrap_or(&cell.input))
            )
            .unwrap();
        } else if let Value::Text(text) = &cell.literal {
            let date = (cell.format.num == NumFormat::IsoDate)
                .then(|| makepad_civil_time::parse_iso(text))
                .flatten();
            if let Some(day) = date {
                let serial = day
                    + if day < makepad_civil_time::from_ymd(1900, 3, 1) {
                        25568
                    } else {
                        25569
                    };
                write!(out, "><v>{serial}</v></c>").unwrap();
            } else {
                let id = strings.intern(text.clone());
                *count += 1;
                write!(out, r#" t="s"><v>{id}</v></c>"#).unwrap();
            }
        } else if cell.literal == Value::Empty {
            out.push_str("/>");
        } else {
            let (ty, v) = value_xml(&cell.literal);
            write!(out, r#" t="{ty}"><v>{v}</v></c>"#).unwrap();
        }
        if let Some(link) = &cell.hyperlink {
            link_id += 1;
            relation(
                &mut rels,
                link_id,
                &format!("{REL}/hyperlink"),
                &link.target,
                true,
            );
            write!(links, r#"<hyperlink ref="{addr}" r:id="rId{link_id}""#).unwrap();
            if let Some(tip) = &link.tooltip {
                write!(links, r#" tooltip="{}""#, encode_string(tip)).unwrap();
            }
            links.push_str("/>");
        }
    }
    if row.is_some() {
        out.push_str("</row>");
    }
    out.push_str("</sheetData>");
    if !links.is_empty() {
        write!(out, "<hyperlinks>{links}</hyperlinks>").unwrap();
    }
    out.push_str("</worksheet>");
    rels.push_str("</Relationships>");
    Ok((out, (link_id != 0).then_some(rels)))
}

pub fn write_workbook_bytes(wb: &Workbook, meta: &WorkbookMeta) -> Result<Vec<u8>> {
    let active = wb
        .sheets
        .iter()
        .position(|s| !s.hidden)
        .ok_or_else(|| xml("workbook needs a visible worksheet"))?;
    let mut writer = ZipWriter::new();
    let mut members = 0;
    let mut total = 0;
    let mut add = |name: &str, body: &str| -> Result<()> {
        let size = DECL.len() + body.len();
        members += 1;
        total += size;
        if members > MAX_XLSX_MEMBERS
            || size > MAX_XLSX_MEMBER_BYTES
            || total > MAX_XLSX_TOTAL_BYTES
        {
            return Err(limit("workbook exceeds package limits"));
        }
        writer
            .add(name, format!("{DECL}{body}").as_bytes(), ZipMethod::Deflate)
            .map_err(|e| XlsxError::Zip(e.to_string()))
    };
    let mut types = String::from(
        r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/docProps/core.xml" ContentType="application/vnd.openxmlformats-package.core-properties+xml"/>"#,
    );
    for (name, kind) in [
        ("workbook", "sheet.main"),
        ("styles", "styles"),
        ("sharedStrings", "sharedStrings"),
    ] {
        write!(
            types,
            r#"<Override PartName="/xl/{name}.xml" ContentType="{TYPES}{kind}+xml"/>"#
        )
        .unwrap();
    }
    let mut root = relationships();
    relation(
        &mut root,
        1,
        &format!("{REL}/officeDocument"),
        "xl/workbook.xml",
        false,
    );
    relation(
        &mut root,
        2,
        &format!("{PACKAGE}/metadata/core-properties"),
        "docProps/core.xml",
        false,
    );
    root.push_str("</Relationships>");
    add("_rels/.rels", &root)?;
    add(
        "docProps/core.xml",
        &format!(
            r#"<cp:coreProperties xmlns:cp="http://schemas.openxmlformats.org/package/2006/metadata/core-properties" xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title>{}</dc:title><dc:subject>{}</dc:subject><dc:creator>{}</dc:creator><dc:description>{}</dc:description></cp:coreProperties>"#,
            escape(&meta.title),
            escape(&meta.subject),
            escape(&meta.creator),
            escape(&meta.description)
        ),
    )?;
    let mut book = format!(
        r#"<workbook xmlns="{MAIN}" xmlns:r="{REL}"><bookViews><workbookView activeTab="{active}"/></bookViews><sheets>"#
    );
    let mut rels = relationships();
    let mut names = HashSet::new();
    let mut styles = Table::new();
    styles.intern((CellFormat::default(), false));
    let mut strings = Table::new();
    let mut count = 0;
    for (index, sheet) in wb.sheets.iter().enumerate() {
        let id = index + 1;
        let name = encode_string(&name_for_sheet(&sheet.name, &mut names));
        let state = if sheet.hidden {
            r#" state="hidden""#
        } else {
            ""
        };
        write!(
            book,
            r#"<sheet name="{name}" sheetId="{id}" r:id="rId{id}"{state}/>"#
        )
        .unwrap();
        let part = format!("worksheets/sheet{id}.xml");
        write!(
            types,
            r#"<Override PartName="/xl/{part}" ContentType="{TYPES}worksheet+xml"/>"#
        )
        .unwrap();
        relation(&mut rels, id, &format!("{REL}/worksheet"), &part, false);
        let (data, links) = worksheet(sheet, &mut styles, &mut strings, &mut count)?;
        add(&format!("xl/{part}"), &data)?;
        if let Some(links) = links {
            add(&format!("xl/worksheets/_rels/sheet{id}.xml.rels"), &links)?;
        }
    }
    for (offset, kind) in [(1, "styles"), (2, "sharedStrings")] {
        relation(
            &mut rels,
            wb.sheets.len() + offset,
            &format!("{REL}/{kind}"),
            &format!("{kind}.xml"),
            false,
        );
    }
    book.push_str("</sheets></workbook>");
    rels.push_str("</Relationships>");
    types.push_str("</Types>");
    add("[Content_Types].xml", &types)?;
    add("xl/workbook.xml", &book)?;
    add("xl/_rels/workbook.xml.rels", &rels)?;
    add("xl/styles.xml", &styles_xml(&styles.entries))?;
    let mut sst = format!(
        r#"<sst xmlns="{MAIN}" count="{count}" uniqueCount="{}">"#,
        strings.entries.len()
    );
    for text in strings.entries {
        write!(
            sst,
            r#"<si><t xml:space="preserve">{}</t></si>"#,
            encode_string(&text)
        )
        .unwrap();
    }
    sst.push_str("</sst>");
    add("xl/sharedStrings.xml", &sst)?;
    writer.finish().map_err(|e| XlsxError::Zip(e.to_string()))
}

type Parts = HashMap<String, Vec<u8>>;
fn unpack(input: &mut (impl Read + Seek)) -> Result<Parts> {
    let dir = zip_read_central_directory(input).map_err(|e| XlsxError::Zip(format!("{e:?}")))?;
    if dir.file_headers.len() > MAX_XLSX_MEMBERS {
        return Err(limit("too many ZIP members"));
    }
    let mut declared = 0u64;
    for h in &dir.file_headers {
        let size = u64::from(h.uncompressed_size);
        declared += size;
        if size > MAX_XLSX_MEMBER_BYTES as u64 || declared > MAX_XLSX_TOTAL_BYTES as u64 {
            return Err(limit("declared XLSX part size exceeds limit"));
        }
    }
    let mut parts = HashMap::new();
    let mut total = 0;
    for h in dir.file_headers {
        let available = MAX_XLSX_TOTAL_BYTES
            .saturating_sub(total)
            .min(MAX_XLSX_MEMBER_BYTES);
        let data = h.extract_bounded(input, available).map_err(|e| match e {
            ZipError::OutputLimitExceeded => limit("XLSX part exceeds extraction limit"),
            _ => XlsxError::Zip(format!("{}: {e:?}", h.file_name)),
        })?;
        total += data.len();
        if parts.insert(h.file_name, data).is_some() {
            return Err(xml("duplicate package part"));
        }
    }
    Ok(parts)
}

struct Relationship {
    kind: String,
    target: String,
    external: bool,
}
type Rels = HashMap<String, Relationship>;
fn read_relationships(parts: &Parts, owner: &str) -> Result<Rels> {
    let (parent, file) = owner
        .rsplit_once('/')
        .map_or(("", owner), |(p, f)| (&owner[..p.len() + 1], f));
    let path = format!("{parent}_rels/{file}.rels");
    let mut rels = HashMap::new();
    let Some(data) = parts.get(&path) else {
        return Ok(rels);
    };
    let mut reader = XmlReader::new(data, "Relationships")?;
    while let Some(event) = reader.next()? {
        if let Event::Start(t) = event {
            if t.name != "Relationship" {
                continue;
            }
            let target = t.required("Target")?;
            let external = t.attr("TargetMode") == Some("External");
            let target = if external {
                target.into()
            } else {
                let mut segments: Vec<_> = if target.starts_with('/') {
                    Vec::new()
                } else {
                    parent.split('/').filter(|s| !s.is_empty()).collect()
                };
                for seg in target.split('/') {
                    match seg {
                        "" | "." => {}
                        ".." => {
                            segments
                                .pop()
                                .ok_or_else(|| xml("relationship outside package"))?;
                        }
                        seg => segments.push(seg),
                    }
                }
                segments.join("/")
            };
            let rel = Relationship {
                kind: t.required("Type")?.rsplit('/').next().unwrap_or("").into(),
                target,
                external,
            };
            if rels.insert(t.required("Id")?.into(), rel).is_some() {
                return Err(xml("duplicate relationship id"));
            }
        }
    }
    Ok(rels)
}
fn part<'a>(parts: &'a Parts, path: &str) -> Result<&'a [u8]> {
    parts
        .get(path)
        .map(Vec::as_slice)
        .ok_or_else(|| xml(&format!("missing package part {path}")))
}
fn by_kind<'a>(rels: &'a Rels, kind: &str) -> Option<&'a str> {
    rels.values()
        .find(|r| r.kind == kind && !r.external)
        .map(|r| r.target.as_str())
}
fn metadata(data: &[u8]) -> Result<WorkbookMeta> {
    let mut out = WorkbookMeta::default();
    let mut r = XmlReader::new(data, "coreProperties")?;
    while let Some(event) = r.next()? {
        if let Event::Text(s) = event {
            match r.stack.last().map(|n| local(n)) {
                Some("title") => out.title.push_str(&s),
                Some("creator") => out.creator.push_str(&s),
                Some("subject") => out.subject.push_str(&s),
                Some("description") => out.description.push_str(&s),
                _ => {}
            }
        }
    }
    Ok(out)
}

fn read_strings(data: &[u8]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut text = String::new();
    let mut r = XmlReader::new(data, "sst")?;
    while let Some(event) = r.next()? {
        match event {
            Event::Start(t) if t.name == "si" => text.clear(),
            Event::Text(s)
                if r.stack.last().is_some_and(|n| local(n) == "t")
                    && !r.stack.iter().any(|n| local(n) == "rPh") =>
            {
                text.push_str(&s)
            }
            Event::End("si") => out.push(decode_string(&text)),
            _ => {}
        }
    }
    Ok(out)
}

fn number_format(id: usize, code: Option<&String>) -> NumFormat {
    use NumFormat::*;
    if let Some(code) = code {
        // Ignore literals, escaped characters and locale/color specifications
        // when recognizing date tokens.
        let mut quoted = false;
        let mut bracket = false;
        let mut chars = code.chars();
        while let Some(c) = chars.next() {
            match c {
                '"' => quoted = !quoted,
                '\\' | '_' | '*' if !quoted => {
                    chars.next();
                }
                '[' if !quoted => bracket = true,
                ']' if !quoted => bracket = false,
                'y' | 'Y' | 'd' | 'D' if !bracket && !quoted => return IsoDate,
                _ => {}
            }
        }
        if code.contains('€') {
            return CurrencyEur;
        }
        if code.contains('£') {
            return CurrencyGbp;
        }
        if code.contains('$') {
            return CurrencyUsd;
        }
        if code.contains('%') {
            return Percent;
        }
        if code.contains("#,##0") {
            return Thousands;
        }
        if code.contains("0.00") {
            return Fixed2;
        }
    }
    match id {
        2 => Fixed2,
        3 | 4 => Thousands,
        5..=8 => CurrencyUsd,
        9 | 10 => Percent,
        14..=22 | 45..=47 => IsoDate,
        _ => General,
    }
}
fn read_styles(data: &[u8]) -> Result<Vec<CellFormat>> {
    let mut nums = HashMap::new();
    let mut fonts = Vec::new();
    let mut font = (false, false);
    let mut styles = Vec::new();
    let mut in_xfs = false;
    let mut r = XmlReader::new(data, "styleSheet")?;
    while let Some(event) = r.next()? {
        match event {
            Event::Start(t) => match t.name {
                "numFmt" => {
                    nums.insert(t.index("numFmtId")?, t.required("formatCode")?.to_owned());
                }
                "font" => font = (false, false),
                "b" => font.0 = !matches!(t.attr("val"), Some("false" | "0")),
                "i" => font.1 = !matches!(t.attr("val"), Some("false" | "0")),
                "cellXfs" => in_xfs = true,
                "xf" if in_xfs => {
                    let id = t
                        .attr("numFmtId")
                        .unwrap_or("0")
                        .parse()
                        .map_err(|_| xml("bad number format index"))?;
                    let idx = t
                        .attr("fontId")
                        .unwrap_or("0")
                        .parse::<usize>()
                        .map_err(|_| xml("bad font index"))?;
                    let (bold, italic) = fonts.get(idx).copied().unwrap_or_default();
                    styles.push(CellFormat {
                        bold,
                        italic,
                        num: number_format(id, nums.get(&id)),
                        ..Default::default()
                    });
                }
                "alignment" if in_xfs => {
                    if let Some(fmt) = styles.last_mut() {
                        fmt.align = match t.attr("horizontal") {
                            Some("center" | "centerContinuous") => HAlign::Center,
                            Some("left") => HAlign::Left,
                            Some("right") => HAlign::Right,
                            _ => HAlign::Auto,
                        };
                    }
                }
                _ => {}
            },
            Event::End("font") => fonts.push(font),
            Event::End("cellXfs") => in_xfs = false,
            _ => {}
        }
    }
    Ok(styles)
}
fn position(s: &str) -> Result<Pos> {
    sheet::name_pos(s)
        .filter(|&(r, c)| r < ROW_LIMIT && c < COL_LIMIT)
        .ok_or_else(|| xml("invalid Excel cell reference"))
}
#[derive(Default)]
struct InputCell {
    pos: Pos,
    fmt: CellFormat,
    ty: String,
    value: String,
    inline: String,
    formula: Option<String>,
    shared: Option<usize>,
}
impl InputCell {
    fn value(&self, strings: &[String]) -> Result<Value> {
        match self.ty.as_str() {
            "s" => self
                .value
                .trim()
                .parse::<usize>()
                .ok()
                .and_then(|i| strings.get(i))
                .cloned()
                .map(Value::Text)
                .ok_or_else(|| xml("invalid shared string index")),
            "inlineStr" => Ok(Value::Text(decode_string(&self.inline))),
            "str" | "d" => Ok(Value::Text(decode_string(&self.value))),
            "b" => Ok(Value::Bool(match self.value.trim() {
                "1" | "true" => true,
                "0" | "false" => false,
                _ => return Err(xml("invalid boolean")),
            })),
            "e" => Ok(Value::Err(match self.value.as_str() {
                "#DIV/0!" => ErrKind::Div0,
                "#REF!" => ErrKind::Ref,
                "#NAME?" => ErrKind::Name,
                "#NUM!" => ErrKind::Num,
                "#CIRC!" => ErrKind::Circ,
                "#ERROR!" => ErrKind::Parse,
                _ => ErrKind::Value,
            })),
            "" | "n" if self.value.is_empty() => Ok(Value::Empty),
            "" | "n" => self
                .value
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite())
                .map(Value::Num)
                .ok_or_else(|| xml("invalid numeric cell")),
            _ => Err(xml("unknown cell type")),
        }
    }
}
fn read_sheet(
    data: &[u8],
    name: String,
    strings: &[String],
    styles: &[CellFormat],
    rels: &Rels,
    date1904: bool,
) -> Result<Sheet> {
    let mut sheet = Sheet::new(name);
    let mut r = XmlReader::new(data, "worksheet")?;
    let mut cell: Option<InputCell> = None;
    let mut row = 0;
    let mut col = 0;
    let mut shared = HashMap::new();
    let mut followers = Vec::new();
    let mut links = Vec::new();
    while let Some(event) = r.next()? {
        match event {
            Event::Start(t) => match t.name {
                "row" => {
                    if t.attr("r").is_some() {
                        row = t
                            .index("r")?
                            .checked_sub(1)
                            .ok_or_else(|| xml("invalid row"))?;
                    }
                    col = 0;
                }
                "col" => {
                    let (a, b) = (t.index("min")?, t.index("max")?);
                    if a == 0 || b < a || b > COL_LIMIT {
                        return Err(xml("invalid column range"));
                    }
                    if let Some(w) = t.attr("width") {
                        let w = w
                            .parse::<f64>()
                            .ok()
                            .filter(|w| w.is_finite())
                            .ok_or_else(|| xml("invalid width"))?;
                        for i in a - 1..b {
                            sheet.col_widths.insert(i, 7.0 * w);
                        }
                    }
                }
                "c" => {
                    let pos = t.attr("r").map(position).transpose()?.unwrap_or((row, col));
                    if pos.0 >= ROW_LIMIT || pos.1 >= COL_LIMIT {
                        return Err(xml("cell outside Excel grid"));
                    }
                    col = pos.1 + 1;
                    let fmt = if t.attr("s").is_some() {
                        styles
                            .get(t.index("s")?)
                            .cloned()
                            .ok_or_else(|| xml("invalid cell style index"))?
                    } else {
                        styles.first().cloned().unwrap_or_default()
                    };
                    cell = Some(InputCell {
                        pos,
                        fmt,
                        ty: t.attr("t").unwrap_or("n").into(),
                        ..Default::default()
                    });
                }
                "f" => {
                    if let Some(c) = &mut cell {
                        c.formula = Some(String::new());
                        if t.attr("t") == Some("shared") {
                            c.shared = Some(t.index("si")?);
                        }
                    }
                }
                "hyperlink" => {
                    let addr = t.required("ref")?.split(':').next().unwrap_or("");
                    let pos = position(addr)?;
                    let loc = t.attr("location");
                    let mut target = if let Some(id) = t.attr("id") {
                        rels.get(id)
                            .filter(|r| r.kind == "hyperlink" && r.external)
                            .ok_or_else(|| xml("missing hyperlink relationship"))?
                            .target
                            .clone()
                    } else {
                        String::new()
                    };
                    if let Some(loc) = loc {
                        target.push('#');
                        target.push_str(loc);
                    }
                    links.push((
                        pos,
                        CellHyperlink {
                            target,
                            tooltip: t.attr("tooltip").map(decode_string),
                        },
                    ));
                }
                _ => {}
            },
            Event::Text(text) => {
                if let Some(c) = &mut cell {
                    match r.stack.last().map(|n| local(n)) {
                        Some("t") if !r.stack.iter().any(|n| local(n) == "rPh") => {
                            c.inline.push_str(&text)
                        }
                        Some("v") => c.value.push_str(&text),
                        Some("f") => {
                            if let Some(f) = &mut c.formula {
                                f.push_str(&text);
                            }
                        }
                        _ => {}
                    }
                }
            }
            Event::End("row") => row = row.saturating_add(1),
            Event::End("c") => {
                let c = cell.take().ok_or_else(|| xml("unexpected cell end"))?;
                let value = c.value(strings)?;
                if let Some(expr) = c.formula {
                    if let Some(id) = c.shared {
                        if expr.is_empty() {
                            followers.push((c.pos, id, c.fmt, value));
                            continue;
                        }
                        shared.insert(
                            id,
                            (
                                c.pos,
                                formula::parse(&expr).map_err(|_| xml("invalid shared formula"))?,
                            ),
                        );
                    }
                    sheet.set_cell_raw(c.pos, &format!("={expr}"), c.fmt, None);
                    sheet.set_formula_cache(c.pos, value);
                } else {
                    let value = match value {
                        Value::Num(n) if c.fmt.num == NumFormat::IsoDate => {
                            let day = if date1904 {
                                (n.floor() + f64::from(makepad_civil_time::from_ymd(1904, 1, 1)))
                                    as i32
                            } else {
                                sheet::excel_day(n)
                            };
                            Value::Text(makepad_civil_time::format_iso(day))
                        }
                        value => value,
                    };
                    let input = match &value {
                        Value::Num(_) => c.value,
                        other => other.to_text(),
                    };
                    sheet.set_literal_raw(c.pos, input, value, c.fmt);
                }
            }
            _ => {}
        }
    }
    for (pos, id, fmt, value) in followers {
        let (base, expr) = shared
            .get(&id)
            .ok_or_else(|| xml("missing shared formula base"))?;
        let expr = expr.translate(
            pos.0 as isize - base.0 as isize,
            pos.1 as isize - base.1 as isize,
        );
        sheet.set_cell_raw(pos, &format!("={}", expr.to_formula()), fmt, None);
        sheet.set_formula_cache(pos, value);
    }
    for (p, link) in links {
        sheet.set_hyperlink(p, Some(link));
    }
    Ok(sheet)
}
pub fn read_workbook_bytes(bytes: &[u8]) -> Result<(Workbook, WorkbookMeta)> {
    read_parts(unpack(&mut Cursor::new(bytes))?)
}
fn read_parts(parts: Parts) -> Result<(Workbook, WorkbookMeta)> {
    let root = read_relationships(&parts, "")?;
    let path = by_kind(&root, "officeDocument").unwrap_or("xl/workbook.xml");
    let rels = read_relationships(&parts, path)?;
    let meta = by_kind(&root, "core-properties")
        .map(|p| metadata(part(&parts, p)?))
        .transpose()?
        .unwrap_or_default();
    let strings = by_kind(&rels, "sharedStrings")
        .map(|p| read_strings(part(&parts, p)?))
        .transpose()?
        .unwrap_or_default();
    let styles = by_kind(&rels, "styles")
        .map(|p| read_styles(part(&parts, p)?))
        .transpose()?
        .unwrap_or_default();
    let mut book = Workbook::default();
    book.sheets.clear();
    let mut r = XmlReader::new(part(&parts, path)?, "workbook")?;
    let mut date1904 = false;
    while let Some(event) = r.next()? {
        if let Event::Start(t) = event {
            if t.name == "workbookPr" {
                date1904 = matches!(t.attr("date1904"), Some("1" | "true"));
            }
            if t.name != "sheet" {
                continue;
            }
            let rel = rels
                .get(t.required("id")?)
                .filter(|r| !r.external && r.kind == "worksheet")
                .ok_or_else(|| xml("missing worksheet relationship"))?;
            let mut s = read_sheet(
                part(&parts, &rel.target)?,
                decode_string(t.required("name")?),
                &strings,
                &styles,
                &read_relationships(&parts, &rel.target)?,
                date1904,
            )?;
            s.hidden = matches!(t.attr("state"), Some("hidden" | "veryHidden"));
            book.sheets.push(s);
        }
    }
    if book.sheets.is_empty() {
        return Err(xml("workbook has no worksheets"));
    }
    book.active = book.sheets.iter().position(|s| !s.hidden).unwrap_or(0);
    book.recalc_all();
    Ok((book, meta))
}
pub fn save_workbook_atomic(path: &Path, wb: &Workbook, meta: &WorkbookMeta) -> Result<()> {
    crate::docs::write_atomic(path, &write_workbook_bytes(wb, meta)?).map_err(XlsxError::Io)
}
pub fn load_workbook(path: &Path) -> Result<(Workbook, WorkbookMeta)> {
    let file = std::fs::File::open(path).map_err(|e| XlsxError::Io(e.to_string()))?;
    read_parts(unpack(&mut std::io::BufReader::new(file))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use makepad_zip_file::Packed;
    fn pos(s: &str) -> Pos {
        position(s).unwrap()
    }

    #[test]
    fn round_trip_formulas_formats_widths_hyperlinks_and_hidden_mail_links() {
        let mut book = Workbook::default();
        book.rename_sheet(0, "Invoices");
        let s = book.sheet_mut();
        s.col_widths.insert(3, 154.0);
        for (addr, input, fmt) in [
            ("A2", "2023-05-14", NumFormat::IsoDate),
            ("D2", "USD", NumFormat::General),
            ("D3", "EUR", NumFormat::General),
            ("D4", "USD", NumFormat::General),
            ("E2", "125.5", NumFormat::CurrencyUsd),
            ("E3", "260", NumFormat::CurrencyEur),
            ("E4", "14.5", NumFormat::CurrencyGbp),
            ("F2", "=SUM(E2:E4)", NumFormat::Thousands),
            ("F3", r#"=SUMIF(D2:D4,"USD",E2:E4)"#, NumFormat::CurrencyUsd),
            ("F4", "=IFERROR(1/0,0)", NumFormat::Fixed2),
            ("F5", "=TRUE", NumFormat::General),
            ("F6", r#"="Paid today""#, NumFormat::General),
            ("F7", "=1/0", NumFormat::General),
        ] {
            s.set_cell_raw(
                pos(addr),
                input,
                CellFormat {
                    num: fmt,
                    ..Default::default()
                },
                None,
            );
        }
        for (addr, label, target) in [
            ("G2", "Email", "https://example.test/mail?id=1&x=3"),
            ("H2", "Attachment", "file:///invoices/42.pdf"),
        ] {
            s.set_cell_raw(
                pos(addr),
                label,
                CellFormat {
                    bold: true,
                    italic: true,
                    align: HAlign::Center,
                    ..Default::default()
                },
                Some(CellHyperlink {
                    target: target.into(),
                    tooltip: Some("Open <invoice>".into()),
                }),
            );
        }
        let hidden = book.ensure_hidden_sheet("_MailLinks");
        book.sheets[hidden].set_cell_raw((0, 0), "msg_42", CellFormat::default(), None);
        book.recalc_all();
        let meta = WorkbookMeta {
            title: "Invoices & credits".into(),
            subject: "Quarter".into(),
            creator: "Sheets".into(),
            description: "<Q1>".into(),
        };
        let bytes = write_workbook_bytes(&book, &meta).unwrap();
        let parts = unpack(&mut Cursor::new(&bytes)).unwrap();
        for path in [
            "[Content_Types].xml",
            "_rels/.rels",
            "docProps/core.xml",
            "xl/workbook.xml",
            "xl/styles.xml",
            "xl/sharedStrings.xml",
            "xl/_rels/workbook.xml.rels",
            "xl/worksheets/sheet1.xml",
            "xl/worksheets/_rels/sheet1.xml.rels",
            "xl/worksheets/sheet2.xml",
        ] {
            assert!(parts.contains_key(path), "{path}");
        }
        assert!(std::str::from_utf8(&parts["xl/styles.xml"])
            .unwrap()
            .contains("gray125"));
        let sheet_xml = std::str::from_utf8(&parts["xl/worksheets/sheet1.xml"]).unwrap();
        assert!(sheet_xml.contains("<f>SUM(E2:E4)</f><v>400</v>"));
        assert!(sheet_xml.find("</sheetData>") < sheet_xml.find("<hyperlinks>"));
        let (mut loaded, actual_meta) = read_workbook_bytes(&bytes).unwrap();
        assert_eq!(meta, actual_meta);
        assert!(loaded.sheet_by_name("_MailLinks").unwrap().hidden);
        assert_eq!(loaded.sheet().value(pos("F3")), Value::Num(140.0));
        for (original, actual) in book.sheets.iter().zip(&loaded.sheets) {
            assert_eq!(original.name, actual.name);
            assert_eq!(original.col_widths, actual.col_widths);
            for (p, c) in original.cells_iter() {
                assert_eq!(c.input, actual.input(p));
                assert_eq!(c.format, actual.format(p));
                assert_eq!(c.hyperlink.as_ref(), actual.hyperlink(p));
                assert_eq!(original.value(p), actual.value(p));
            }
        }
        let p = pos("G2");
        loaded.set_cell_with_link(p, "Replaced", None, None);
        assert!(loaded.undo());
        assert_eq!(loaded.sheet().hyperlink(p), book.sheet().hyperlink(p));
        assert!(loaded.redo());
        assert!(loaded.sheet().hyperlink(p).is_none());
        loaded.fill((pos("H2"), pos("H2")), (pos("H2"), pos("H3")));
        assert_eq!(
            loaded.sheet().hyperlink(pos("H3")),
            book.sheet().hyperlink(pos("H2"))
        );
    }
    #[test]
    fn reads_excel_serial_dates_inline_strings_rich_sst_and_shared_formulas() {
        let mut z = ZipWriter::new();
        for (path,text) in [
            ("xl/workbook.xml",r#"<workbook xmlns:r="r"><sheets><sheet name="Example" r:id="w1"/></sheets></workbook>"#),
            ("xl/_rels/workbook.xml.rels",r#"<Relationships><Relationship Id="w1" Type="r/worksheet" Target="/xl/worksheets/data.xml"/><Relationship Id="s" Type="r/styles" Target="styles.xml"/><Relationship Id="t" Type="r/sharedStrings" Target="sharedStrings.xml"/></Relationships>"#),
            ("xl/styles.xml",r#"<styleSheet><cellStyleXfs><xf numFmtId="0"/></cellStyleXfs><cellXfs><xf numFmtId="0"/><xf numFmtId="14"/></cellXfs></styleSheet>"#),
            ("xl/sharedStrings.xml",r#"<sst><si><r><t>Rich </t></r><r><t>&#x26; &#116;ext</t></r></si></sst>"#),
            ("xl/worksheets/data.xml", "\u{feff}<?xml version='1.0'?><worksheet xmlns:x='x'><!-- chart --><x:sheetData><row r='1'><c r='A1' s='1'><v>45060</v></c><c r='B1' t='inlineStr'><is><t><![CDATA[=literal & ]]></t><t>_x0041_</t></is></c><c r='C1' t='s'><v>0</v></c></row><row r='2'><c r='B2'><v>2</v></c><c r='C2'><v>3</v></c><c r='D2'><f t='shared' ref='D2:D3' si='0'>$B2+C2</f><v>5</v></c></row><row r='3'><c r='B3'><v>4</v></c><c r='C3'><v>6</v></c><c r='D3'><f t='shared' si='0'/><v>10</v></c></row></x:sheetData></worksheet>"),
        ] { z.add(path,text.as_bytes(),ZipMethod::Deflate).unwrap(); }
        let (book, _) = read_workbook_bytes(&z.finish().unwrap()).unwrap();
        let sheet = book.sheet();
        assert_eq!(sheet.input(pos("A1")), "2023-05-14");
        assert_eq!(sheet.value(pos("B1")), Value::Text("=literal & A".into()));
        assert_eq!(sheet.input(pos("C1")), "Rich & text");
        assert_eq!(sheet.input(pos("D3")), "=$B3+C3");
        assert_eq!(sheet.value(pos("D3")), Value::Num(10.0));
        let mut book = book;
        book.fill((pos("B1"), pos("B1")), (pos("B1"), pos("B2")));
        assert_eq!(
            book.sheet().value(pos("B2")),
            Value::Text("=literal & A".into())
        );
        assert!(book.undo());
        assert_eq!(book.sheet().value(pos("D2")), Value::Num(5.0));
        assert_eq!(sheet::excel_day(59.0), sheet::excel_day(60.0));
        assert_eq!(
            makepad_civil_time::format_iso(sheet::excel_day(61.0)),
            "1900-03-01"
        );
    }
    #[test]
    fn sanitizes_xml_controls_sheet_names_and_rejects_zip_bombs() {
        let mut book = Workbook::default();
        book.rename_sheet(0, "Invoices:2023/Q1?");
        book.set_input((0, 0), "A\x00B\x0b & _x0041_");
        book.add_sheet();
        book.rename_sheet(1, "invoices:2023/Q1?");
        let bytes = write_workbook_bytes(&book, &WorkbookMeta::default()).unwrap();
        let (wb, _) = read_workbook_bytes(&bytes).unwrap();
        assert_eq!(wb.sheets[0].name, "Invoices_2023_Q1_");
        assert_ne!(
            wb.sheets[0].name.to_lowercase(),
            wb.sheets[1].name.to_lowercase()
        );
        assert_eq!(wb.sheet().input((0, 0)), "AB & _x0041_");
        // Exercise the package-level mapping with one short, ordinary XML part.
        let text = br#"<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData/></worksheet>"#;
        for declared in [MAX_XLSX_MEMBER_BYTES + 1, 100] {
            let mut writer = ZipWriter::new();
            writer
                .add_deflated("sheet.xml", declared as u64, &Packed::new(text), &[])
                .unwrap();
            assert!(matches!(
                read_workbook_bytes(&writer.finish().unwrap()),
                Err(XlsxError::LimitExceeded(_))
            ));
        }
    }
    #[test]
    fn atomic_save_preserves_target_and_cleans_temp() {
        let dir = std::env::temp_dir().join(format!(
            "sheets-atomic-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("invoices.XLSX");
        let mut wb = Workbook::default();
        let meta = WorkbookMeta::default();
        wb.set_input((0, 0), "first");
        save_workbook_atomic(&path, &wb, &meta).unwrap();
        wb.set_input((0, 0), "second");
        save_workbook_atomic(&path, &wb, &meta).unwrap();
        assert_eq!(
            load_workbook(&path).unwrap().0.sheet().input((0, 0)),
            "second"
        );
        wb.sheets.clear();
        assert!(save_workbook_atomic(&path, &wb, &meta).is_err());
        assert_eq!(
            load_workbook(&path).unwrap().0.sheet().input((0, 0)),
            "second"
        );
        let occupied = dir.join("subdir");
        std::fs::create_dir(&occupied).unwrap();
        assert!(save_workbook_atomic(&occupied, &Workbook::default(), &meta).is_err());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        std::fs::remove_dir(&occupied).unwrap();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
