//! Persistent cookie jar JSON serialization, parsing and atomic file storage.

use super::{
    has_prefix_ignore_case, valid_pair, Cookie, CookieJar, CookieLimits, SameSite,
};
use crate::{url::canonical_domain, PublicSuffixList};
use makepad_civil_time::now_secs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LockResult, Mutex, MutexGuard};

// Persistence: a versioned JSON file of the persistent (non-session) cookies.
//
// {"version":1,"cookies":[{"name":"SOCS","value":"...","domain":"google.com",
//   "host_only":false,"path":"/","expires":1812345678,"created_at":1796500000,
//   "last_access":1796500000,"secure":true,"http_only":false,"same_site":"Lax"}]}

const PERSIST_VERSION: i64 = 1;

fn json_string(out: &mut String, s: &str) {
    use std::fmt::Write as _;
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

enum Json {
    Null,
    Bool(bool),
    Int(i64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

/// A strict JSON reader for the cookie file. Numbers are integers only; any
/// other number, a raw control byte or trailing data makes the file invalid.
struct JsonReader<'a> {
    s: &'a [u8],
    pos: usize,
    depth: usize,
}
impl JsonReader<'_> {
    fn parse(text: &str) -> Option<Json> {
        let mut r = JsonReader {
            s: text.as_bytes(),
            pos: 0,
            depth: 0,
        };
        let value = r.value()?;
        r.ws();
        (r.pos == r.s.len()).then_some(value)
    }
    fn ws(&mut self) {
        while matches!(self.s.get(self.pos), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }
    fn peek(&mut self) -> Option<u8> {
        self.ws();
        self.s.get(self.pos).copied()
    }
    fn literal(&mut self, word: &str, value: Json) -> Option<Json> {
        let end = self.pos + word.len();
        (self.s.get(self.pos..end)? == word.as_bytes()).then(|| {
            self.pos = end;
            value
        })
    }
    fn value(&mut self) -> Option<Json> {
        match self.peek()? {
            b'{' | b'[' if self.depth >= 16 => None,
            b'{' => {
                self.pos += 1;
                self.depth += 1;
                let mut fields = Vec::new();
                if self.peek()? == b'}' {
                    self.pos += 1;
                } else {
                    loop {
                        self.ws();
                        let key = self.string()?;
                        if self.peek()? != b':' {
                            return None;
                        }
                        self.pos += 1;
                        fields.push((key, self.value()?));
                        match self.peek()? {
                            b',' => self.pos += 1,
                            b'}' => {
                                self.pos += 1;
                                break;
                            }
                            _ => return None,
                        }
                    }
                }
                self.depth -= 1;
                Some(Json::Obj(fields))
            }
            b'[' => {
                self.pos += 1;
                self.depth += 1;
                let mut items = Vec::new();
                if self.peek()? == b']' {
                    self.pos += 1;
                } else {
                    loop {
                        items.push(self.value()?);
                        match self.peek()? {
                            b',' => self.pos += 1,
                            b']' => {
                                self.pos += 1;
                                break;
                            }
                            _ => return None,
                        }
                    }
                }
                self.depth -= 1;
                Some(Json::Arr(items))
            }
            b'"' => self.string().map(Json::Str),
            b't' => self.literal("true", Json::Bool(true)),
            b'f' => self.literal("false", Json::Bool(false)),
            b'n' => self.literal("null", Json::Null),
            b'-' | b'0'..=b'9' => {
                let start = self.pos;
                self.pos += usize::from(self.s[self.pos] == b'-');
                while self.s.get(self.pos).is_some_and(u8::is_ascii_digit) {
                    self.pos += 1;
                }
                if matches!(self.s.get(self.pos), Some(b'.' | b'e' | b'E')) {
                    return None;
                }
                std::str::from_utf8(&self.s[start..self.pos]).ok()?.parse().ok().map(Json::Int)
            }
            _ => None,
        }
    }
    fn hex4(&mut self) -> Option<u32> {
        let digits = self.s.get(self.pos..self.pos + 4)?;
        self.pos += 4;
        if !digits.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        u32::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
    }
    fn string(&mut self) -> Option<String> {
        if self.s.get(self.pos) != Some(&b'"') {
            return None;
        }
        self.pos += 1;
        let mut out = String::new();
        loop {
            let start = self.pos;
            while self.s.get(self.pos).is_some_and(|&b| b != b'"' && b != b'\\' && b >= 0x20) {
                self.pos += 1;
            }
            // The stops are ASCII, so the slice is on character boundaries.
            out.push_str(std::str::from_utf8(&self.s[start..self.pos]).ok()?);
            match *self.s.get(self.pos)? {
                b'"' => {
                    self.pos += 1;
                    return Some(out);
                }
                b'\\' => {
                    let escape = *self.s.get(self.pos + 1)?;
                    self.pos += 2;
                    out.push(match escape {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let hi = self.hex4()?;
                            let code = match hi {
                                0xD800..=0xDBFF => {
                                    if self.s.get(self.pos..self.pos + 2)? != b"\\u" {
                                        return None;
                                    }
                                    self.pos += 2;
                                    let lo = self.hex4()?;
                                    if !(0xDC00..=0xDFFF).contains(&lo) {
                                        return None;
                                    }
                                    0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00)
                                }
                                0xDC00..=0xDFFF => return None,
                                code => code,
                            };
                            char::from_u32(code)?
                        }
                        _ => return None,
                    });
                }
                _ => return None,
            }
        }
    }
}

fn field<'a>(fields: &'a [(String, Json)], key: &str) -> Option<&'a Json> {
    fields.iter().find(|(k, _)| k == key).map(|(_, v)| v)
}

impl CookieJar {
    /// The persistent cookies alive at `now`, oldest first. Session cookies
    /// are never written.
    pub fn to_persistent_json(&self, now: i64) -> String {
        let mut cookies: Vec<&Cookie> = self
            .cookies
            .iter()
            .filter(|c| c.expires.is_some_and(|t| t > now))
            .collect();
        cookies.sort_by_key(|c| (c.created_at, c.seq));
        let mut out = format!("{{\"version\":{PERSIST_VERSION},\"cookies\":[");
        for (i, c) in cookies.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"name\":");
            json_string(&mut out, &c.name);
            out.push_str(",\"value\":");
            json_string(&mut out, &c.value);
            out.push_str(",\"domain\":");
            json_string(&mut out, &c.domain);
            out.push_str(&format!(
                ",\"host_only\":{},\"path\":",
                c.host_only
            ));
            json_string(&mut out, &c.path);
            out.push_str(&format!(
                ",\"expires\":{},\"created_at\":{},\"last_access\":{},\"secure\":{},\"http_only\":{},\"same_site\":\"{}\"}}",
                c.expires.unwrap_or(0),
                c.created_at,
                c.last_access,
                c.secure,
                c.http_only,
                match c.same_site {
                    SameSite::Strict => "Strict",
                    SameSite::Lax => "Lax",
                    SameSite::None => "None",
                }
            ));
        }
        out.push_str("]}");
        out
    }
    /// Loads a jar written by `to_persistent_json`. A corrupt, truncated or
    /// unknown-version file gives an empty jar; invalid cookies are skipped.
    pub fn from_persistent_json(json: &str, now: i64) -> Self {
        Self::from_persistent_json_with(json, now, PublicSuffixList::default(), CookieLimits::default())
    }
    pub fn from_persistent_json_with(
        json: &str,
        now: i64,
        suffixes: PublicSuffixList,
        limits: CookieLimits,
    ) -> Self {
        let mut jar = Self {
            suffixes,
            limits,
            ..Self::default()
        };
        let Some(Json::Obj(root)) = JsonReader::parse(json) else {
            return jar;
        };
        if !matches!(field(&root, "version"), Some(Json::Int(PERSIST_VERSION))) {
            return jar;
        }
        let Some(Json::Arr(items)) = field(&root, "cookies") else {
            return jar;
        };
        for item in items {
            let Json::Obj(fields) = item else { continue };
            if let Some(cookie) = jar.loaded_cookie(fields, now) {
                jar.cookies.retain(|c| !c.same_key(&cookie));
                jar.cookies.push(cookie);
            }
        }
        // Stable: file order breaks ties in creation time.
        jar.cookies.sort_by_key(|c| c.created_at);
        for (seq, c) in jar.cookies.iter_mut().enumerate() {
            c.seq = seq as u64;
        }
        jar.next_seq = jar.cookies.len() as u64;
        jar.enforce_all();
        jar
    }
    /// One cookie from the file, re-checked against the rules `store` enforces.
    fn loaded_cookie(&self, fields: &[(String, Json)], now: i64) -> Option<Cookie> {
        let text = |k| match field(fields, k)? {
            Json::Str(v) => Some(v.as_str()),
            _ => None,
        };
        let flag = |k| match field(fields, k)? {
            Json::Bool(v) => Some(*v),
            _ => None,
        };
        let int = |k| match field(fields, k)? {
            Json::Int(v) => Some(*v),
            _ => None,
        };
        let (name, value, domain, path) = (text("name")?, text("value")?, text("domain")?, text("path")?);
        let (host_only, secure, http_only) = (flag("host_only")?, flag("secure")?, flag("http_only")?);
        let (expires, created_at) = (int("expires")?, int("created_at")?);
        let last_access = int("last_access").unwrap_or(created_at);
        let same_site = match text("same_site")? {
            "Strict" => SameSite::Strict,
            "Lax" => SameSite::Lax,
            "None" => SameSite::None,
            _ => return None,
        };
        if !valid_pair(name, value, self.limits.max_cookie_bytes)
            || expires <= now
            || !path.starts_with('/')
            || canonical_domain(domain).ok().as_deref() != Some(domain)
            || (!host_only
                && (domain.starts_with('[')
                    || domain.parse::<std::net::Ipv4Addr>().is_ok()
                    || self.suffixes.registrable(domain).is_none()))
            || (same_site == SameSite::None && !secure)
            || (has_prefix_ignore_case(name, "__Secure-") && !secure)
            || (has_prefix_ignore_case(name, "__Host-") && (!secure || !host_only || path != "/"))
        {
            return None;
        }
        Some(Cookie {
            name: name.into(),
            value: value.into(),
            domain: domain.into(),
            host_only,
            path: path.into(),
            expires: Some(expires.min(now.saturating_add(self.limits.max_lifetime_secs))),
            created_at,
            last_access,
            seq: 0,
            secure,
            http_only,
            same_site,
        })
    }
}

#[derive(Debug)]
struct PersistSink {
    path: PathBuf,
    io_lock: Mutex<()>,
    flushed_rev: AtomicU64,
}

/// A cookie jar shared by every tab and worker of a browser profile, with
/// optional atomic persistence of its persistent cookies to a file.
#[derive(Debug)]
pub struct SharedCookieJar {
    jar: Mutex<CookieJar>,
    persist: Option<PersistSink>,
}
impl Default for SharedCookieJar {
    fn default() -> Self {
        Self::in_memory()
    }
}
impl SharedCookieJar {
    pub fn in_memory() -> Self {
        Self::new(CookieJar::default())
    }
    pub fn new(jar: CookieJar) -> Self {
        Self {
            jar: Mutex::new(jar),
            persist: None,
        }
    }
    /// Loads `path` if it exists; later `flush_if_dirty` calls write it.
    /// An unreadable or corrupt file starts an empty jar.
    pub fn load_or_create(path: PathBuf) -> Self {
        let jar = match std::fs::read_to_string(&path) {
            Ok(text) => CookieJar::from_persistent_json(&text, now_secs()),
            Err(err) => {
                if err.kind() != io::ErrorKind::NotFound {
                    eprintln!("[web-net] cookie store {} unreadable, starting empty: {err}", path.display());
                }
                CookieJar::default()
            }
        };
        let flushed_rev = AtomicU64::new(jar.persistent_revision());
        Self {
            jar: Mutex::new(jar),
            persist: Some(PersistSink {
                path,
                io_lock: Mutex::new(()),
                flushed_rev,
            }),
        }
    }
    pub fn path(&self) -> Option<&Path> {
        self.persist.as_ref().map(|p| p.path.as_path())
    }
    pub fn lock(&self) -> LockResult<MutexGuard<'_, CookieJar>> {
        self.jar.lock()
    }
    /// Writes the persistent cookies if they changed since the last write:
    /// a sibling temp file, fsync, then rename over the store. The jar lock
    /// is never held across disk I/O.
    pub fn flush_if_dirty(&self) -> io::Result<()> {
        let Some(sink) = &self.persist else {
            return Ok(());
        };
        let (rev, json) = {
            let jar = self.lock().unwrap_or_else(|e| e.into_inner());
            let rev = jar.persistent_revision();
            if rev <= sink.flushed_rev.load(Ordering::Acquire) {
                return Ok(());
            }
            (rev, jar.to_persistent_json(now_secs()))
        };
        let _io = sink.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        if rev <= sink.flushed_rev.load(Ordering::Acquire) {
            return Ok(());
        }
        if let Some(dir) = sink.path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let mut tmp_name = sink.path.file_name().unwrap_or_default().to_os_string();
        tmp_name.push(format!(".tmp.{}.{rev}", std::process::id()));
        let tmp = sink.path.with_file_name(tmp_name);
        let write = || -> io::Result<()> {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&tmp)?;
            file.write_all(json.as_bytes())?;
            file.sync_all()?;
            drop(file);
            std::fs::rename(&tmp, &sink.path)
        };
        if let Err(err) = write() {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
        sink.flushed_rev.fetch_max(rev, Ordering::AcqRel);
        Ok(())
    }
}

