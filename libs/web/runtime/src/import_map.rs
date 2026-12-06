//! Per-document HTML import maps. Parse and validate a block before merging any of its entries.
use makepad_web_net::Url;
use std::collections::{HashMap, HashSet};

pub const MAX_IMPORT_MAP_BYTES: usize = 256 * 1024;
pub const MAX_IMPORT_MAP_ENTRIES: usize = 1024;
pub const MAX_JSON_DEPTH: usize = 16;

type SpecifierMap = Vec<(String, Option<Url>)>;

#[derive(Clone, Debug, Default)]
pub(crate) struct ImportMap {
    imports: SpecifierMap,
    scopes: Vec<(String, SpecifierMap)>,
}

fn url_like(input: &str, base: &Url) -> Option<Url> {
    if input.starts_with('/') || input.starts_with("./") || input.starts_with("../") {
        Url::parse_with_base(input, base).ok()
    } else {
        Url::parse(input).ok()
    }
}

fn longest_first<T>(map: &mut [(String, T)]) {
    map.sort_unstable_by(|(a, _), (b, _)| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
}

fn scope_matches(scope: &str, referrer: &str) -> bool {
    scope == referrer || (scope.ends_with('/') && referrer.starts_with(scope))
}

fn lookup(map: &SpecifierMap, spec: &str, prefix_allowed: bool) -> Result<Option<Url>, String> {
    for (key, address) in map {
        let exact = key == spec;
        if !exact && !(prefix_allowed && key.ends_with('/') && spec.starts_with(key)) {
            continue;
        }
        let address = address.as_ref().ok_or_else(|| format!("Import map blocks {spec}"))?;
        if exact {
            return Ok(Some(address.clone()));
        }
        let resolved = Url::parse_with_base(&spec[key.len()..], address)
            .map_err(|_| format!("Invalid import map suffix for {key}"))?;
        if !resolved.to_string().starts_with(&address.to_string()) {
            return Err(format!("Import escapes mapped prefix {key}"));
        }
        return Ok(Some(resolved));
    }
    Ok(None)
}

impl ImportMap {
    pub fn resolve(
        &self,
        specifier: &str,
        referrer: &Url,
        resolved_specifiers: Option<&mut HashSet<String>>,
    ) -> Result<Url, String> {
        let url = url_like(specifier, referrer);
        let normalized = url.as_ref().map(Url::as_str);
        let spec = normalized.as_deref().unwrap_or(specifier);
        let prefix_allowed = url.as_ref().is_none_or(|u| {
            matches!(u.scheme(), "ftp" | "file" | "http" | "https" | "ws" | "wss")
        });
        let from = referrer.to_string();
        let scoped = self.scopes.iter().filter(|(scope, _)| scope_matches(scope, &from)).map(|(_, m)| m);
        let mut mapped = None;
        for map in scoped.chain(std::iter::once(&self.imports)) {
            if let Some(address) = lookup(map, spec, prefix_allowed)? {
                mapped = Some(address);
                break;
            }
        }
        let result = mapped.or(url).ok_or_else(|| format!("Unmapped module specifier {specifier}"))?;
        if let Some(set) = resolved_specifiers {
            // Serialized URLs percent-encode NUL. Keep the referrer so an import in one
            // scope does not freeze unrelated scopes in subsequently registered maps.
            set.insert(format!("{from}\0{spec}"));
        }
        Ok(result)
    }

    pub fn parse_and_merge(
        &mut self,
        json_text: &str,
        base_url: &Url,
        resolved_specifiers: &HashSet<String>,
    ) -> Result<Vec<String>, String> {
        if json_text.len() > MAX_IMPORT_MAP_BYTES {
            return Err("Import map exceeds byte limit".into());
        }
        let mut parser = JsonParser { rest: json_text, entries: 0 };
        let Json::Object(properties) = parser.value(0)? else {
            return Err("Import map must be a JSON object".into());
        };
        if !parser.whitespace().is_empty() {
            return Err("Unexpected text after import map".into());
        }
        let mut warnings = Vec::new();
        let mut imports = HashMap::new();
        let mut scopes = HashMap::new();
        for (key, value) in properties {
            match key.as_str() {
                "imports" => {
                    let Json::Object(entries) = value else { return Err("imports must be an object".into()) };
                    imports = normalize(entries, base_url, &mut warnings);
                }
                "scopes" => {
                    let Json::Object(entries) = value else { return Err("scopes must be an object".into()) };
                    for (scope, value) in entries {
                        match (Url::parse_with_base(&scope, base_url), value) {
                            (Ok(scope_url), Json::Object(entries)) => {
                                scopes.insert(scope_url.to_string(), normalize(entries, base_url, &mut warnings));
                            }
                            _ => warnings.push(format!("Invalid import map scope {scope}")),
                        }
                    }
                }
                _ => warnings.push(format!("Unknown import map property {key}")),
            }
        }
        // Stage just the additions. A rejected block leaves the document map intact
        // without cloning URLs from previously registered blocks.
        let additions = |old: &[(String, Option<Url>)], incoming: HashMap<String, Option<Url>>, scope: Option<&str>| {
            let existing: HashSet<_> = old.iter().map(|(key, _)| key.as_str()).collect();
            incoming.into_iter().filter(|(key, _)| {
                if existing.contains(key.as_str()) { return false; }
                !resolved_specifiers.iter().any(|entry| {
                    let (from, used) = entry.split_once('\0').unwrap_or(("", entry));
                    (from.is_empty() || scope.is_none_or(|s| scope_matches(s, from)))
                        && (used == key || (key.ends_with('/') && used.starts_with(key)))
                })
            }).collect::<SpecifierMap>()
        };
        let imports = additions(&self.imports, imports, None);
        let mut size = self.imports.len() + self.scopes.iter().map(|(_, m)| 1 + m.len()).sum::<usize>() + imports.len();
        let mut scope_additions = Vec::new();
        for (scope, entries) in scopes {
            let index = self.scopes.iter().position(|(s, _)| *s == scope);
            let old = index.map_or(&[][..], |i| self.scopes[i].1.as_slice());
            let added = additions(old, entries, Some(&scope));
            size += added.len() + usize::from(index.is_none());
            scope_additions.push((index, scope, added));
        }
        if size > MAX_IMPORT_MAP_ENTRIES {
            return Err("Import map exceeds entry limit".into());
        }
        self.imports.extend(imports);
        longest_first(&mut self.imports);
        for (index, scope, mut added) in scope_additions {
            if let Some(i) = index {
                let map = &mut self.scopes[i].1;
                map.extend(added);
                longest_first(map);
            } else {
                longest_first(&mut added);
                self.scopes.push((scope, added));
            }
        }
        longest_first(&mut self.scopes);
        Ok(warnings)
    }
}

fn normalize(entries: Members, base: &Url, warnings: &mut Vec<String>) -> HashMap<String, Option<Url>> {
    let mut result = HashMap::new();
    for (specifier, value) in entries {
        if specifier.is_empty() {
            warnings.push("Empty import map key".into());
            continue;
        }
        let key = url_like(&specifier, base).map_or(specifier, |u| u.to_string());
        let target = match value {
            Json::Null => None,
            Json::String(v) => match url_like(&v, base) {
                Some(u) if !key.ends_with('/') || u.to_string().ends_with('/') => Some(u),
                _ => {
                    warnings.push(format!("Invalid import map address for {key}"));
                    continue;
                }
            },
            _ => {
                warnings.push(format!("Invalid import map value for {key}"));
                continue;
            }
        };
        result.insert(key, target);
    }
    result
}

type Members = Vec<(String, Json)>;
enum Json {
    Object(Members),
    String(String),
    Null,
    Other,
}

/// Only objects, strings and null have meaning to import maps. Discard array
/// contents and scalar values after checking their complete JSON grammar.
struct JsonParser<'a> {
    rest: &'a str,
    entries: usize,
}

impl JsonParser<'_> {
    fn whitespace(&mut self) -> &str {
        self.rest = self.rest.trim_start_matches([' ', '\n', '\r', '\t']);
        self.rest
    }

    fn eat(&mut self, token: &str) -> bool {
        if let Some(rest) = self.rest.strip_prefix(token) {
            self.rest = rest;
            true
        } else {
            false
        }
    }

    fn count_entry(&mut self) -> Result<(), String> {
        self.entries += 1;
        if self.entries > MAX_IMPORT_MAP_ENTRIES {
            return Err("Import map exceeds entry limit".into());
        }
        Ok(())
    }

    fn value(&mut self, depth: usize) -> Result<Json, String> {
        self.whitespace();
        if self.rest.starts_with(['{', '[']) {
            if depth >= MAX_JSON_DEPTH {
                return Err("Import map JSON nesting limit exceeded".into());
            }
            let object = self.eat("{");
            let close = if object { "}" } else { self.eat("["); "]" };
            let mut members = Vec::new();
            let mut positions = HashMap::new();
            self.whitespace();
            if !self.eat(close) {
                loop {
                    self.whitespace();
                    if object {
                        let key = self.string()?;
                        if depth != 0 || !matches!(key.as_str(), "imports" | "scopes") {
                            self.count_entry()?;
                        }
                        self.whitespace();
                        if !self.eat(":") { return Err("Expected ':' in JSON object".into()); }
                        let value = self.value(depth + 1)?;
                        if let Some(&i) = positions.get(&key) {
                            members[i] = (key, value);
                        } else {
                            positions.insert(key.clone(), members.len());
                            members.push((key, value));
                        }
                    } else {
                        self.count_entry()?;
                        self.value(depth + 1)?;
                    }
                    self.whitespace();
                    if self.eat(close) { break; }
                    if !self.eat(",") { return Err("Expected ',' in import map JSON".into()); }
                }
            }
            return Ok(if object { Json::Object(members) } else { Json::Other });
        }
        if self.rest.starts_with('"') { return self.string().map(Json::String); }
        if self.eat("null") { return Ok(Json::Null); }
        if self.eat("true") || self.eat("false") { return Ok(Json::Other); }
        self.eat("-");
        if !self.eat("0") { self.digits()?; }
        if self.eat(".") { self.digits()?; }
        if self.eat("E") || self.eat("e") {
            if !self.eat("+") { self.eat("-"); }
            self.digits()?;
        }
        Ok(Json::Other)
    }

    fn digits(&mut self) -> Result<(), String> {
        let rest = self.rest.trim_start_matches(|c: char| c.is_ascii_digit());
        if rest.len() == self.rest.len() { return Err("Expected a JSON digit".into()); }
        self.rest = rest;
        Ok(())
    }

    fn hex4(&mut self) -> Result<u32, String> {
        let digits = self.rest.get(..4).filter(|s| s.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or("Invalid Unicode escape in import map")?;
        self.rest = &self.rest[4..];
        Ok(u32::from_str_radix(digits, 16).unwrap())
    }

    fn string(&mut self) -> Result<String, String> {
        if !self.eat("\"") { return Err("Expected a JSON string".into()); }
        let mut value = String::new();
        loop {
            let end = self.rest.bytes().position(|b| b < 0x20 || b == b'"' || b == b'\\')
                .ok_or("Unterminated import map string")?;
            value.push_str(&self.rest[..end]);
            self.rest = &self.rest[end..];
            if self.eat("\"") { return Ok(value); }
            if !self.eat("\\") { return Err("Control character in import map string".into()); }
            let escaped = self.rest.chars().next().ok_or("Invalid JSON escape")?;
            self.rest = &self.rest[escaped.len_utf8()..];
            value.push(match escaped {
                '"' | '\\' | '/' => escaped,
                'b' => '\u{8}', 'f' => '\u{c}', 'n' => '\n', 'r' => '\r', 't' => '\t',
                'u' => {
                    let mut code = self.hex4()?;
                    if (0xd800..0xdc00).contains(&code) && self.rest.starts_with("\\u") {
                        let saved = self.rest;
                        self.rest = &self.rest[2..];
                        let low = self.hex4()?;
                        if (0xdc00..0xe000).contains(&low) {
                            code = 0x10000 + ((code - 0xd800) << 10) + low - 0xdc00;
                        } else {
                            self.rest = saved;
                        }
                    }
                    char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER)
                }
                _ => return Err("Invalid JSON escape".into()),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn longest_prefix_scopes_blocks_and_freezing() {
        let base = Url::parse("https://page.test/app/index.html").unwrap();
        let other = Url::parse_with_base("/other/main.mjs", &base).unwrap();
        let mut map = ImportMap::default();
        let mut used = HashSet::new();
        let warnings = map.parse_and_merge(r#"{"imports":{"p/":"/pkg/","p/x/":"./x/","bad":"bare","q":"./q.js"},
            "scopes":{"/app/":{"q":null,"exact":"/scoped"},"/app/index":{"exact":null}}}"#, &base, &used).unwrap();
        assert_eq!(warnings.len(), 1);
        assert!(map.resolve("bad", &base, None).is_err());
        assert_eq!(map.resolve("exact", &base, None).unwrap().path(), "/scoped");
        assert!(map.resolve("q", &base, None).is_err());
        assert_eq!(map.resolve("q", &other, None).unwrap().path(), "/app/q.js");
        assert_eq!(map.resolve("p/x/f.js", &base, Some(&mut used)).unwrap().path(), "/app/x/f.js");
        assert!(map.resolve("p/../f.js", &base, None).is_err());
        assert!(map.resolve("p/%2e%2e/f.js", &base, None).is_err());
        map.resolve("./sub/f.js", &base, Some(&mut used)).unwrap();
        map.parse_and_merge(r#"{"imports":{"q":"/new","p/x/f.js":"/new","./sub/":"/new/"},
            "scopes":{"/other/":{"p/x/f.js":"/other.js"},"/app/":{"p/x/f.js":null}}}"#, &base, &used).unwrap();
        assert_eq!(map.resolve("p/x/f.js", &base, None).unwrap().path(), "/app/x/f.js");
        assert_eq!(map.resolve("p/x/f.js", &other, None).unwrap().path(), "/other.js");
        assert_eq!(map.resolve("./sub/f.js", &base, None).unwrap().path(), "/app/sub/f.js");
        assert_eq!(map.resolve("q", &other, None).unwrap().path(), "/app/q.js");
    }

    #[test]
    fn json_validation_and_registration_limits_are_atomic() {
        let base = Url::parse("https://page.test/").unwrap();
        let mut map = ImportMap::default();
        let used = HashSet::new();
        map.parse_and_merge(r#"{"\u0069mports":{"\ud83d\ude00":"/a","\ud83d\ude00":"/b"}}"#, &base, &used).unwrap();
        assert_eq!(map.resolve("😀", &base, None).unwrap().path(), "/b");
        for bad in ["null", "[]", "{\"x\":01}", "{\"x\":-1.e+4}", "{\"imports\":[],\"x\":1}",
                    r#"{"x":"\u+abc"}"#, r#"{"x":"\x20"}"#, "{\"x\":[1,]}", "{}x"] {
            assert!(map.parse_and_merge(bad, &base, &used).is_err(), "{bad}");
        }
        let too_deep = format!(r#"{{"x":{}null{}}}"#, "[".repeat(MAX_JSON_DEPTH), "]".repeat(MAX_JSON_DEPTH));
        assert!(map.parse_and_merge(&too_deep, &base, &used).is_err());
        assert!(map.parse_and_merge(&" ".repeat(MAX_IMPORT_MAP_BYTES + 1), &base, &used).is_err());
        let entries = (0..MAX_IMPORT_MAP_ENTRIES).map(|i| format!(r#""k{i}":"/{i}""#)).collect::<Vec<_>>().join(",");
        let full = format!(r#"{{"imports":{{{entries}}}}}"#);
        assert!(map.parse_and_merge(&full, &base, &used).is_err());
        assert!(map.resolve("k1", &base, None).is_err());
        assert_eq!(map.resolve("😀", &base, None).unwrap().path(), "/b");
        ImportMap::default().parse_and_merge(&full, &base, &used).unwrap();
    }
}
