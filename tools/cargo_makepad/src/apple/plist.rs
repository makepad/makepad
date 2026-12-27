//! The XML property lists of provisioning profiles, entitlements and Info.plist files.
//! `plutil` turns the other plist formats into XML first.

use crate::desktop_bundle::xml_escape;
use std::fmt;

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Plist {
    Dict(Vec<(String, Plist)>),
    Array(Vec<Plist>),
    String(String),
    Bool(bool),
    /// The tag and text of an `integer`, `real`, `date` or `data` element.
    Other(String, String),
}

impl Plist {
    pub(super) fn parse(xml: &str) -> Option<Plist> {
        let mut parser = Parser(xml);
        parser.next_tag().filter(|tag| tag.starts_with("plist"))?;
        let root = parser.next_tag()?;
        parser.value(root)
    }

    pub(super) fn get(&self, key: &str) -> Option<&Plist> {
        self.entries().iter().find(|(entry, _)| entry == key).map(|(_, value)| value)
    }

    pub(super) fn entries(&self) -> &[(String, Plist)] {
        match self {
            Plist::Dict(entries) => entries,
            _ => &[],
        }
    }

    pub(super) fn items(&self) -> &[Plist] {
        match self {
            Plist::Array(items) => items,
            _ => &[],
        }
    }

    pub(super) fn text(&self) -> Option<&str> {
        match self {
            Plist::String(text) | Plist::Other(_, text) => Some(text),
            _ => None,
        }
    }

    pub(super) fn to_xml(&self) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">
<plist version=\"1.0\">
{}</plist>
",
            self.to_element()
        )
    }

    fn to_element(&self) -> String {
        match self {
            Plist::Dict(entries) => {
                let entries: String = entries
                    .iter()
                    .map(|(key, value)| format!("<key>{}</key>\n{}", xml_escape(key), value.to_element()))
                    .collect();
                format!("<dict>\n{entries}</dict>\n")
            }
            Plist::Array(items) => {
                format!("<array>\n{}</array>\n", items.iter().map(Plist::to_element).collect::<String>())
            }
            Plist::String(text) => format!("<string>{}</string>\n", xml_escape(text)),
            Plist::Bool(value) => format!("<{value}/>\n"),
            Plist::Other(tag, text) => format!("<{tag}>{text}</{tag}>\n"),
        }
    }
}

impl fmt::Display for Plist {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Plist::Dict(entries) => {
                let entries: Vec<String> =
                    entries.iter().map(|(key, value)| format!("{key} = {value}")).collect();
                f.write_str(&entries.join(", "))
            }
            Plist::Array(items) => {
                let items: Vec<String> = items.iter().map(Plist::to_string).collect();
                write!(f, "[{}]", items.join(", "))
            }
            Plist::String(text) | Plist::Other(_, text) => f.write_str(text),
            Plist::Bool(value) => write!(f, "{value}"),
        }
    }
}

struct Parser<'a>(&'a str);

impl<'a> Parser<'a> {
    /// What's between the next `<` and `>`, past any declarations and comments.
    fn next_tag(&mut self) -> Option<&'a str> {
        loop {
            let (_, rest) = self.0.split_once('<')?;
            let (tag, rest) = rest.split_once(if rest.starts_with("!--") { "-->" } else { ">" })?;
            self.0 = rest;
            if !tag.starts_with(['!', '?']) {
                return Some(tag);
            }
        }
    }

    fn text(&mut self, tag: &str) -> Option<String> {
        let (text, rest) = self.0.split_once(&format!("</{tag}>"))?;
        self.0 = rest;
        Some(
            text.replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&quot;", "\"")
                .replace("&apos;", "'")
                .replace("&amp;", "&"),
        )
    }

    fn value(&mut self, tag: &str) -> Option<Plist> {
        Some(match tag {
            "dict/" => Plist::Dict(Vec::new()),
            "dict" => {
                let mut entries = Vec::new();
                while self.next_tag()? == "key" {
                    let key = self.text("key")?;
                    let tag = self.next_tag()?;
                    entries.push((key, self.value(tag)?));
                }
                Plist::Dict(entries)
            }
            "array/" => Plist::Array(Vec::new()),
            "array" => {
                let mut items = Vec::new();
                loop {
                    match self.next_tag()? {
                        "/array" => break Plist::Array(items),
                        tag => items.push(self.value(tag)?),
                    }
                }
            }
            "string/" => Plist::String(String::new()),
            "string" => Plist::String(self.text(tag)?),
            "true/" => Plist::Bool(true),
            "false/" => Plist::Bool(false),
            // `data` is wrapped and indented.
            "integer" | "real" | "date" | "data" => {
                Plist::Other(tag.to_string(), self.text(tag)?.split_whitespace().collect())
            }
            _ => return None,
        })
    }
}
