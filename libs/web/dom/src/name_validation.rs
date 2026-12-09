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

#[inline]
fn is_ascii_whitespace(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\x0c' | '\r' | ' ')
}

/// WHATWG DOM PR #1079 "valid element local name".
pub fn is_valid_element_local_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if first.is_ascii_alphabetic() {
        chars.all(|c| c != '\0' && !is_ascii_whitespace(c) && c != '/' && c != '>')
    } else if first == ':' || first == '_' || (first as u32) >= 0x80 {
        chars.all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '-' | '.' | ':' | '_')
                || (c as u32) >= 0x80
        })
    } else {
        false
    }
}

/// WHATWG DOM PR #1079 "valid attribute local name".
pub fn is_valid_attribute_local_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c != '\0' && !is_ascii_whitespace(c) && c != '/' && c != '=' && c != '>')
}

/// WHATWG DOM PR #1079 "valid namespace prefix" (colons separate prefix and
/// local name; `=` is allowed in prefixes).
pub fn is_valid_namespace_prefix(prefix: &str) -> bool {
    !prefix.is_empty()
        && prefix
            .chars()
            .all(|c| c != '\0' && !is_ascii_whitespace(c) && c != '/' && c != ':' && c != '>')
}

/// WHATWG DOM PR #1079 "valid doctype name".
pub fn is_valid_doctype_name(name: &str) -> bool {
    name.chars().all(|c| c != '\0' && !is_ascii_whitespace(c) && c != '>')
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

#[inline]
fn is_ascii_whitespace_u16(u: u16) -> bool {
    matches!(u, 0x09 | 0x0A | 0x0C | 0x0D | 0x20)
}

#[inline]
fn is_ascii_alpha_u16(u: u16) -> bool {
    matches!(u, 0x41..=0x5A | 0x61..=0x7A)
}

#[inline]
fn is_ascii_alnum_u16(u: u16) -> bool {
    is_ascii_alpha_u16(u) || matches!(u, 0x30..=0x39)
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
    let Some((&first, rest)) = units.split_first() else {
        return false;
    };
    if is_ascii_alpha_u16(first) {
        rest.iter()
            .all(|&u| u != 0 && !is_ascii_whitespace_u16(u) && u != b'/' as u16 && u != b'>' as u16)
    } else if first == b':' as u16 || first == b'_' as u16 || first >= 0x80 {
        rest.iter().all(|&u| {
            is_ascii_alnum_u16(u)
                || matches!(u, 0x2D | 0x2E | 0x3A | 0x5F)
                || u >= 0x80
        })
    } else {
        false
    }
}

/// WHATWG DOM PR #1079 "valid attribute local name" over raw UTF-16 code units.
pub fn is_valid_attribute_local_name_utf16(units: &[u16]) -> bool {
    !units.is_empty()
        && units.iter().all(|&u| {
            u != 0
                && !is_ascii_whitespace_u16(u)
                && u != b'/' as u16
                && u != b'=' as u16
                && u != b'>' as u16
        })
}

/// WHATWG DOM PR #1079 "valid namespace prefix" over raw UTF-16 code units.
pub fn is_valid_namespace_prefix_utf16(units: &[u16]) -> bool {
    !units.is_empty()
        && units.iter().all(|&u| {
            u != 0
                && !is_ascii_whitespace_u16(u)
                && u != b'/' as u16
                && u != b':' as u16
                && u != b'>' as u16
        })
}

/// WHATWG DOM PR #1079 "valid doctype name" over raw UTF-16 code units.
pub fn is_valid_doctype_name_utf16(units: &[u16]) -> bool {
    units
        .iter()
        .all(|&u| u != 0 && !is_ascii_whitespace_u16(u) && u != b'>' as u16)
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
        Some((p, l)) => {
            if !is_valid_namespace_prefix(p) {
                return Err(NameValidationError::InvalidCharacter);
            }
            let valid_local = if is_element {
                !l.contains(':') && is_valid_element_local_name(l)
            } else {
                !l.contains(':') && is_valid_attribute_local_name(l)
            };
            if !valid_local {
                return Err(NameValidationError::InvalidCharacter);
            }
            (Some(p), l)
        }
        None => {
            let valid = if is_element {
                is_valid_element_local_name(qualified_name)
            } else {
                is_valid_attribute_local_name(qualified_name)
            };
            if !valid {
                return Err(NameValidationError::InvalidCharacter);
            }
            (None, qualified_name)
        }
    };
    if prefix.is_some() && ns.is_none() {
        return Err(NameValidationError::Namespace);
    }
    if prefix == Some("xml") && ns != Some(XML_NAMESPACE) {
        return Err(NameValidationError::Namespace);
    }
    if (qualified_name == "xmlns" || prefix == Some("xmlns")) && ns != Some(XMLNS_NAMESPACE) {
        return Err(NameValidationError::Namespace);
    }
    if ns == Some(XMLNS_NAMESPACE) && qualified_name != "xmlns" && prefix != Some("xmlns") {
        return Err(NameValidationError::Namespace);
    }
    Ok((ns, prefix, local_name))
}
