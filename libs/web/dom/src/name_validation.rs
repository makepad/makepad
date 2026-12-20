//! WHATWG DOM §4.9 & PR #1079 XML/HTML element, attribute, prefix, and doctype
//! name validation and namespace extraction.

/// Error raised by [`validate_and_extract_element_ns`] and
/// [`validate_and_extract_attr_ns`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameValidationError {
    /// `InvalidCharacterError` (WHATWG DOM §4.9).
    InvalidCharacter,
    /// `NamespaceError` (WHATWG DOM §4.9).
    Namespace,
}

pub const XML_NAMESPACE: &str = "http://www.w3.org/XML/1998/namespace";
pub const XMLNS_NAMESPACE: &str = "http://www.w3.org/2000/xmlns/";

// The local-name rules only distinguish ASCII code units. UTF-8 bytes
// above 127 and UTF-16 units above 127 (even lone surrogates) all pass.
fn name_bytes(units: &[u16]) -> impl Iterator<Item = u8> + '_ {
    units.iter().map(|&u| u.min(0x80) as u8)
}

fn doctype_byte(c: u8) -> bool {
    !matches!(c, 0 | b'>') && !c.is_ascii_whitespace()
}

fn tag_byte(c: u8) -> bool {
    c != b'/' && doctype_byte(c)
}

fn attr_byte(c: u8) -> bool {
    c != b'=' && tag_byte(c)
}

fn prefix_byte(c: u8) -> bool {
    c != b':' && tag_byte(c)
}

fn element_name(mut bytes: impl Iterator<Item = u8>) -> bool {
    match bytes.next() {
        Some(c) if c.is_ascii_alphabetic() => bytes.all(tag_byte),
        Some(b':' | b'_' | 0x80..=0xff) => bytes.all(|c| {
            !c.is_ascii() || c.is_ascii_alphanumeric() || matches!(c, b'-' | b'.' | b':' | b'_')
        }),
        _ => false,
    }
}

/// WHATWG DOM PR #1079 "valid element local name".
pub fn is_valid_element_local_name(name: &str) -> bool {
    element_name(name.bytes())
}

/// WHATWG DOM PR #1079 "valid attribute local name".
pub fn is_valid_attribute_local_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(attr_byte)
}

/// WHATWG DOM PR #1079 "valid namespace prefix" (colons separate prefix and
/// local name; `=` is allowed in prefixes).
pub fn is_valid_namespace_prefix(prefix: &str) -> bool {
    !prefix.is_empty() && prefix.bytes().all(prefix_byte)
}

/// WHATWG DOM PR #1079 "valid doctype name".
pub fn is_valid_doctype_name(name: &str) -> bool {
    name.bytes().all(doctype_byte)
}

/// XML 1.0 Fifth Edition `NameStartChar`.
#[inline]
fn is_xml_name_start_char(c: char) -> bool {
    matches!(
        c as u32,
        0x3A
            | 0x41..=0x5A
            | 0x5F
            | 0x61..=0x7A
            | 0xC0..=0xD6
            | 0xD8..=0xF6
            | 0xF8..=0x2FF
            | 0x370..=0x37D
            | 0x37F..=0x1FFF
            | 0x200C..=0x200D
            | 0x2070..=0x218F
            | 0x2C00..=0x2FEF
            | 0x3001..=0xD7FF
            | 0xF900..=0xFDCF
            | 0xFDF0..=0xFFFD
            | 0x10000..=0xEFFFF
    )
}

/// XML 1.0 Fifth Edition `NameChar`.
#[inline]
fn is_xml_name_char(c: char) -> bool {
    is_xml_name_start_char(c)
        || matches!(
            c as u32,
            0x2D | 0x2E | 0x30..=0x39 | 0xB7 | 0x0300..=0x036F | 0x203F..=0x2040
        )
}

/// XML 1.0 Fifth Edition `Name` production (WHATWG DOM §4.9 `createProcessingInstruction` target).
pub fn is_valid_xml_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    is_xml_name_start_char(first) && chars.all(is_xml_name_char)
}

/// WHATWG DOM §4.9 `Document.createProcessingInstruction(target, data)` validation:
/// `target` must match the XML `Name` production and `data` must not contain `"?>"`.
pub fn is_valid_processing_instruction(target: &str, data: &str) -> bool {
    is_valid_xml_name(target) && !data.contains("?>")
}

/// XML 1.0 Fifth Edition `Name` production over raw UTF-16 code units.
/// Rejects unpaired surrogates (`U+D800..=U+DFFF`) rather than mapping them to
/// `U+FFFD` (which is a valid `NameStartChar`).
pub fn is_valid_xml_name_utf16(units: &[u16]) -> bool {
    let mut decoded = char::decode_utf16(units.iter().copied());
    let Some(Ok(first)) = decoded.next() else {
        return false;
    };
    is_xml_name_start_char(first) && decoded.all(|res| matches!(res, Ok(c) if is_xml_name_char(c)))
}

/// WHATWG DOM §4.9 `Document.createProcessingInstruction(target, data)` validation
/// over raw UTF-16 code units.
pub fn is_valid_processing_instruction_utf16(target: &[u16], data: &[u16]) -> bool {
    is_valid_xml_name_utf16(target) && !data.windows(2).any(|w| w == [b'?' as u16, b'>' as u16])
}

/// WHATWG DOM PR #1079 "valid element local name" over raw UTF-16 code units.
pub fn is_valid_element_local_name_utf16(units: &[u16]) -> bool {
    element_name(name_bytes(units))
}

/// WHATWG DOM PR #1079 "valid attribute local name" over raw UTF-16 code units.
pub fn is_valid_attribute_local_name_utf16(units: &[u16]) -> bool {
    !units.is_empty() && name_bytes(units).all(attr_byte)
}

/// WHATWG DOM PR #1079 "valid namespace prefix" over raw UTF-16 code units.
pub fn is_valid_namespace_prefix_utf16(units: &[u16]) -> bool {
    !units.is_empty() && name_bytes(units).all(prefix_byte)
}

/// WHATWG DOM PR #1079 "valid doctype name" over raw UTF-16 code units.
pub fn is_valid_doctype_name_utf16(units: &[u16]) -> bool {
    name_bytes(units).all(doctype_byte)
}

/// WHATWG DOM §4.9 "validate and extract" for element qualified names.
/// Returns `(normalized_namespace, prefix, local_name)`.
pub fn validate_and_extract_element_ns<'a>(
    namespace: Option<&'a str>,
    qualified_name: &'a str,
) -> Result<(Option<&'a str>, Option<&'a str>, &'a str), NameValidationError> {
    validate_and_extract_ns(namespace, qualified_name, true)
}

/// WHATWG DOM §4.9 "validate and extract" for attribute qualified names.
/// Returns `(normalized_namespace, prefix, local_name)`.
pub fn validate_and_extract_attr_ns<'a>(
    namespace: Option<&'a str>,
    qualified_name: &'a str,
) -> Result<(Option<&'a str>, Option<&'a str>, &'a str), NameValidationError> {
    validate_and_extract_ns(namespace, qualified_name, false)
}

fn validate_and_extract_ns<'a>(
    namespace: Option<&'a str>,
    qualified_name: &'a str,
    is_element: bool,
) -> Result<(Option<&'a str>, Option<&'a str>, &'a str), NameValidationError> {
    let ns = namespace.filter(|s| !s.is_empty());
    let (prefix, local_name) = match qualified_name.split_once(':') {
        Some((p, local)) if is_valid_namespace_prefix(p) && !local.contains(':') => (Some(p), local),
        Some(_) => return Err(NameValidationError::InvalidCharacter),
        None => (None, qualified_name),
    };
    let valid = if is_element {
        is_valid_element_local_name(local_name)
    } else {
        is_valid_attribute_local_name(local_name)
    };
    if !valid { return Err(NameValidationError::InvalidCharacter); }
    let xmlns = qualified_name == "xmlns" || prefix == Some("xmlns");
    if prefix.is_some() && ns.is_none()
        || prefix == Some("xml") && ns != Some(XML_NAMESPACE)
        || xmlns != (ns == Some(XMLNS_NAMESPACE))
    {
        return Err(NameValidationError::Namespace);
    }
    Ok((ns, prefix, local_name))
}

fn custom_name_candidate(tag: &str) -> bool {
    tag.starts_with(|c: char| c.is_ascii_lowercase())
        && tag.contains('-')
        && !matches!(
            tag,
            "annotation-xml"
                | "color-profile"
                | "font-face"
                | "font-face-src"
                | "font-face-uri"
                | "font-face-format"
                | "font-face-name"
                | "missing-glyph"
        )
}

/// The registry uses the local-name spelling rules and excludes ASCII uppercase.
pub fn is_valid_registry_name(tag: &str) -> bool {
    custom_name_candidate(tag) && tag.bytes().all(|c| !c.is_ascii_uppercase() && tag_byte(c))
}

/// The HTML tree checks PCENChar (HTML §4.13.2), which covers XML NameChar
/// except for the colon and ASCII uppercase letters.
pub(crate) fn is_valid_custom_element_name(tag: &str) -> bool {
    custom_name_candidate(tag)
        && tag.chars().skip(1).all(|c| c != ':' && !c.is_ascii_uppercase() && is_xml_name_char(c))
}
