//! WHATWG MIME Sniffing §4.4–4.5 MIME type parsing and serialization.

use crate::http::{split_header_values, token, Headers};
use std::fmt;

/// A parsed MIME type with lowercased type, subtype and parameter names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MimeType {
    pub type_: String,
    pub subtype: String,
    pub parameters: Vec<(String, String)>,
}

fn is_http_ws(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | ' ')
}

fn is_quoted_string_token_char(c: char) -> bool {
    matches!(c as u32, 0x09 | 0x20..=0x7E | 0x80..=0xFF)
}

impl MimeType {
    /// Parses a MIME type string per WHATWG MIME Sniffing §4.4.
    pub fn parse(input: &str) -> Option<Self> {
        let input = input.trim_matches(is_http_ws);
        let (raw_type, rest) = input.split_once('/')?;
        if !token(raw_type) {
            return None;
        }
        let (raw_subtype, params_part) = match rest.find(';') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, ""),
        };
        let raw_subtype = raw_subtype.trim_end_matches(is_http_ws);
        if !token(raw_subtype) {
            return None;
        }
        let mut mime = Self {
            type_: raw_type.to_ascii_lowercase(),
            subtype: raw_subtype.to_ascii_lowercase(),
            parameters: Vec::new(),
        };
        let bytes = params_part.as_bytes();
        let mut pos = 0;
        while pos < bytes.len() {
            // Advance past ';'.
            if bytes[pos] == b';' {
                pos += 1;
            }
            // Skip leading HTTP whitespace.
            while pos < bytes.len() && is_http_ws(bytes[pos] as char) {
                pos += 1;
            }
            let name_start = pos;
            while pos < bytes.len() && bytes[pos] != b';' && bytes[pos] != b'=' {
                pos += 1;
            }
            let param_name = params_part[name_start..pos].to_ascii_lowercase();
            if pos >= bytes.len() {
                break;
            }
            if bytes[pos] == b';' {
                continue;
            }
            // Advance past '='.
            pos += 1;
            if pos >= bytes.len() {
                break;
            }
            let param_value = if bytes[pos] == b'"' {
                // Collect an HTTP quoted string (WHATWG Fetch §2.1).
                pos += 1;
                let mut val = String::new();
                let mut chars = params_part[pos..].char_indices();
                while let Some((off, ch)) = chars.next() {
                    if ch == '\\' {
                        match chars.next() {
                            Some((_, escaped)) => val.push(escaped),
                            None => {
                                val.push('\\');
                                pos = bytes.len();
                                break;
                            }
                        }
                    } else if ch == '"' {
                        pos += off + 1;
                        break;
                    } else {
                        val.push(ch);
                    }
                    if chars.as_str().is_empty() {
                        pos = bytes.len();
                    }
                }
                // Ignore any trailing characters until the next ';'.
                while pos < bytes.len() && bytes[pos] != b';' {
                    pos += 1;
                }
                val
            } else {
                let val_start = pos;
                while pos < bytes.len() && bytes[pos] != b';' {
                    pos += 1;
                }
                let raw_val = params_part[val_start..pos].trim_end_matches(is_http_ws);
                if raw_val.is_empty() {
                    continue;
                }
                raw_val.to_owned()
            };
            if token(&param_name)
                && param_value.chars().all(is_quoted_string_token_char)
                && !mime.parameters.iter().any(|(k, _)| k == &param_name)
            {
                mime.parameters.push((param_name, param_value));
            }
        }
        Some(mime)
    }

    /// Extracts a MIME type from HTTP headers per WHATWG Fetch §2.2.5
    /// ("extract a MIME type"), combining all `Content-Type` header values,
    /// splitting with quoted-string awareness, skipping `*/*` and unparseable
    /// entries, and preserving `charset` across consecutive identical essences.
    pub fn extract_from_headers(headers: &Headers) -> Option<Self> {
        let mut combined = String::new();
        let mut any = false;
        for (k, v) in headers {
            if k.eq_ignore_ascii_case("content-type") {
                if any {
                    combined.push_str(", ");
                }
                combined.push_str(v.trim_matches([' ', '\t']));
                any = true;
            }
        }
        if !any {
            return None;
        }
        let mut charset: Option<String> = None;
        let mut essence: Option<String> = None;
        let mut mime_type: Option<Self> = None;
        for value in split_header_values(&combined) {
            let Some(mut temp) = Self::parse(&value) else {
                continue;
            };
            let temp_essence = temp.essence();
            if temp_essence == "*/*" {
                continue;
            }
            if essence.as_deref() != Some(temp_essence.as_str()) {
                charset = temp.parameter("charset").map(str::to_owned);
                essence = Some(temp_essence);
            } else if temp.parameter("charset").is_none() {
                if let Some(cs) = &charset {
                    temp.parameters.push(("charset".to_owned(), cs.clone()));
                }
            }
            mime_type = Some(temp);
        }
        mime_type
    }

    /// The `type/subtype` essence.
    pub fn essence(&self) -> String {
        format!("{}/{}", self.type_, self.subtype)
    }

    /// Returns the first value of a parameter, matched ASCII case-insensitively.
    pub fn parameter(&self, name: &str) -> Option<&str> {
        self.parameters
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Serializes per WHATWG MIME Sniffing §4.5.
    pub fn serialize(&self) -> String {
        self.to_string()
    }

    /// True for a WHATWG MIME Sniffing §4.6 image MIME type (`image/*`).
    pub fn is_image(&self) -> bool {
        self.type_ == "image"
    }

    /// True for a WHATWG MIME Sniffing §4.6 audio or video MIME type.
    pub fn is_audio_or_video(&self) -> bool {
        self.type_ == "audio"
            || self.type_ == "video"
            || (self.type_ == "application" && self.subtype == "ogg")
    }

    /// True for a WHATWG MIME Sniffing §4.6 font MIME type.
    pub fn is_font(&self) -> bool {
        self.type_ == "font"
            || (self.type_ == "application"
                && matches!(
                    self.subtype.as_str(),
                    "font-cff"
                        | "font-off"
                        | "font-sfnt"
                        | "font-ttf"
                        | "font-woff"
                        | "vnd.ms-fontobject"
                        | "vnd.ms-opentype"
                ))
    }

    /// True for a WHATWG MIME Sniffing §4.6 ZIP-based MIME type.
    pub fn is_zip_based(&self) -> bool {
        self.subtype.ends_with("+zip") || (self.type_ == "application" && self.subtype == "zip")
    }

    /// True for a WHATWG MIME Sniffing §4.6 archive MIME type.
    pub fn is_archive(&self) -> bool {
        self.type_ == "application"
            && matches!(
                self.subtype.as_str(),
                "x-rar-compressed" | "zip" | "x-gzip"
            )
    }

    /// True for a WHATWG MIME Sniffing §4.6 JSON MIME type:
    /// essence `application/json` or `text/json`, or subtype ending in `+json`.
    pub fn is_json(&self) -> bool {
        ((self.type_ == "application" || self.type_ == "text") && self.subtype == "json")
            || self.subtype.ends_with("+json")
    }

    /// True for a WHATWG MIME Sniffing §4.6 XML MIME type:
    /// essence `text/xml` or `application/xml`, or subtype ending in `+xml`.
    pub fn is_xml(&self) -> bool {
        ((self.type_ == "text" || self.type_ == "application") && self.subtype == "xml")
            || self.subtype.ends_with("+xml")
    }

    /// True for a WHATWG MIME Sniffing §4.6 HTML MIME type (`text/html`).
    pub fn is_html(&self) -> bool {
        self.type_ == "text" && self.subtype == "html"
    }

    /// True for any of the 16 WHATWG MIME Sniffing §4.6 JavaScript MIME types.
    pub fn is_javascript(&self) -> bool {
        matches!(
            (self.type_.as_str(), self.subtype.as_str()),
            (
                "application",
                "ecmascript" | "javascript" | "x-ecmascript" | "x-javascript"
            ) | (
                "text",
                "ecmascript"
                    | "javascript"
                    | "javascript1.0"
                    | "javascript1.1"
                    | "javascript1.2"
                    | "javascript1.3"
                    | "javascript1.4"
                    | "javascript1.5"
                    | "jscript"
                    | "livescript"
                    | "x-ecmascript"
                    | "x-javascript"
            )
        )
    }
}

impl fmt::Display for MimeType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.type_, self.subtype)?;
        for (name, value) in &self.parameters {
            write!(f, ";{name}=")?;
            if value.is_empty() || !token(value) {
                f.write_str("\"")?;
                for ch in value.chars() {
                    if ch == '"' || ch == '\\' {
                        f.write_str("\\")?;
                    }
                    write!(f, "{ch}")?;
                }
                f.write_str("\"")?;
            } else {
                f.write_str(value)?;
            }
        }
        Ok(())
    }
}
