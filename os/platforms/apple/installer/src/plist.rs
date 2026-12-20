type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Debug, PartialEq)]
pub enum Plist {
    Dict(Vec<(String, Plist)>),
    Array(Vec<Plist>),
    Str(String),
    Int(i128),
    Bool(bool),
    /// `<real>`, `<date>`, `<data>`: kept as their text.
    Other(String),
}

impl Plist {
    pub fn get(&self, key: &str) -> Option<&Plist> {
        let Plist::Dict(entries) = self else { return None };
        entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }
    pub fn str(&self, key: &str) -> Option<&str> {
        if let Some(Plist::Str(s)) = self.get(key) {
            Some(s)
        } else {
            None
        }
    }
    pub fn u64(&self, key: &str) -> Option<u64> {
        if let Some(Plist::Int(v)) = self.get(key) {
            u64::try_from(*v).ok()
        } else {
            None
        }
    }
    pub fn array(&self, key: &str) -> &[Plist] {
        if let Some(Plist::Array(items)) = self.get(key) {
            items
        } else {
            &[]
        }
    }
}

/// Plists from diskutil nest five levels; the bound only protects the stack from hostile input.
const PLIST_MAX_DEPTH: usize = 64;

struct XmlCursor<'a> {
    s: &'a str,
    at: usize,
}

impl<'a> XmlCursor<'a> {
    /// The next tag: `(name, closing, self_closing)`, skipping `<?...?>`, `<!...>` and comments.
    fn tag(&mut self) -> Result<(&'a str, bool, bool)> {
        loop {
            let rest = self.s[self.at..].trim_start();
            self.at = self.s.len() - rest.len();
            if !rest.starts_with('<') {
                return Err(format!("plist: expected a tag at byte {}", self.at));
            }
            if rest.starts_with("<!--") {
                self.at += rest.find("-->").ok_or("plist: unterminated comment")? + 3;
                continue;
            }
            let end = rest.find('>').ok_or("plist: unterminated tag")?;
            self.at += end + 1;
            let inner = &rest[1..end];
            if inner.starts_with('?') || inner.starts_with('!') {
                continue;
            }
            let (closing, self_closing) = (inner.starts_with('/'), inner.ends_with('/'));
            let name = inner.trim_matches('/').split_whitespace().next().unwrap_or("");
            return Ok((name, closing, self_closing));
        }
    }

    /// Text up to `</name>`, with entities decoded.
    fn text(&mut self, name: &str) -> Result<String> {
        let close = format!("</{name}>");
        let rest = &self.s[self.at..];
        let end = rest.find(&close).ok_or_else(|| format!("plist: missing {close}"))?;
        self.at += end + close.len();
        decode_entities(&rest[..end])
    }

    fn value(&mut self, depth: usize) -> Result<Plist> {
        if depth > PLIST_MAX_DEPTH {
            return Err("plist: nested too deeply".into());
        }
        let (name, closing, empty) = self.tag()?;
        if closing {
            return Err(format!("plist: unexpected </{name}>"));
        }
        Ok(match (name, empty) {
            ("true", true) => Plist::Bool(true),
            ("false", true) => Plist::Bool(false),
            ("dict", true) => Plist::Dict(Vec::new()),
            ("array", true) => Plist::Array(Vec::new()),
            ("string" | "real" | "date" | "data" | "integer", true) => Plist::Str(String::new()),
            ("string", false) => Plist::Str(self.text("string")?),
            ("integer", false) => {
                let t = self.text("integer")?;
                Plist::Int(t.trim().parse().map_err(|_| format!("plist: bad integer {t:?}"))?)
            }
            ("real" | "date" | "data", false) => Plist::Other(self.text(name)?),
            ("array", false) => {
                let mut items = Vec::new();
                loop {
                    let save = self.at;
                    if let (n, true, _) = self.tag()? {
                        if n == "array" {
                            break Plist::Array(items);
                        }
                    }
                    self.at = save;
                    items.push(self.value(depth + 1)?);
                }
            }
            ("dict", false) => {
                let mut entries = Vec::new();
                let mut keys = std::collections::HashSet::new();
                loop {
                    match self.tag()? {
                        ("dict", true, _) => break Plist::Dict(entries),
                        ("key", false, false) => {
                            let key = self.text("key")?;
                            if !keys.insert(key.clone()) {
                                return Err("plist: duplicate dictionary key".into());
                            }
                            entries.push((key, self.value(depth + 1)?));
                        }
                        (n, ..) => return Err(format!("plist: expected <key> in <dict>, found <{n}>")),
                    }
                }
            }
            _ => return Err(format!("plist: unsupported <{name}>")),
        })
    }
}

fn decode_entities(raw: &str) -> Result<String> {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let end = rest[i..].find(';').ok_or("plist: unterminated entity")? + i;
        let code = match &rest[i + 1..end] {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            e if e.starts_with("#x") => u32::from_str_radix(&e[2..], 16).ok().and_then(char::from_u32),
            e if e.starts_with('#') => e[1..].parse().ok().and_then(char::from_u32),
            _ => None,
        };
        out.push(code.ok_or("plist: bad entity")?);
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn parse_xml(xml: &str) -> Result<Plist> {
    let mut c = XmlCursor { s: xml, at: 0 };
    if c.tag()? != ("plist", false, false) {
        return Err("plist: expected <plist>".into());
    }
    let value = c.value(0)?;
    match c.tag()? {
        ("plist", true, _) if c.s[c.at..].trim().is_empty() => Ok(value),
        _ => Err("plist: expected </plist>".into()),
    }
}

pub fn parse_plist(xml: &str) -> crate::Result<Plist> {
    parse_xml(xml).map_err(|detail| crate::InstallerError::ToolFailed { tool: "plist", detail })
}
