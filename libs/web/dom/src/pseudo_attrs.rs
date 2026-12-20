//! Processing instruction pseudo-attributes: a view of the node's data, read
//! with the `PseudoAtts` grammar of "Associating Style Sheets with XML
//! documents" and written back as `name="value"` pairs (DOM §4.13).

use crate::name_validation::is_valid_xml_name;

/// XML 1.0 `Char`.
pub fn is_xml_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..)
}

fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\r' | '\n')
}

/// A value's text with its character and predefined entity references resolved.
fn resolve(mut raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len());
    while let Some(at) = raw.find(|c: char| c == '&' || c == '<' || !is_xml_char(c)) {
        out.push_str(&raw[..at]);
        let reference = raw[at..].strip_prefix('&')?;
        let end = reference.find(';')?;
        let name = &reference[..end];
        out.push(match name {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let number = name.strip_prefix('#')?;
                let (digits, radix) = match number.strip_prefix('x') {
                    Some(hex) => (hex, 16),
                    None => (number, 10),
                };
                if !digits.chars().all(|c| c.is_digit(radix)) {
                    return None;
                }
                char::from_u32(u32::from_str_radix(digits, radix).ok()?).filter(|&c| c != '\0' && is_xml_char(c))?
            }
        });
        raw = &reference[end + 1..];
    }
    out.push_str(raw);
    Some(out)
}

/// The `(name, value)` pairs of `data`, in order. Data that does not match the
/// grammar as a whole, or repeats a name, has none. Cost: linear in the data,
/// plus the square of the attribute count for the repeat check.
pub fn parse_pseudo_attributes(data: &str) -> Vec<(String, String)> {
    parse(data).unwrap_or_default()
}

fn parse(data: &str) -> Option<Vec<(String, String)>> {
    let mut found: Vec<(String, String)> = Vec::new();
    let mut rest = data.trim_start_matches(is_space);
    while !rest.is_empty() {
        let end = rest.find(|c: char| is_space(c) || c == '=')?;
        let name = &rest[..end];
        if !is_valid_xml_name(name) || found.iter().any(|(n, _)| n == name) {
            return None;
        }
        let value = rest[end..].trim_start_matches(is_space).strip_prefix('=')?.trim_start_matches(is_space);
        let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''))?;
        let (raw, after) = value[1..].split_once(quote)?;
        found.push((name.to_owned(), resolve(raw)?));
        rest = after.trim_start_matches(is_space);
        if !rest.is_empty() && rest.len() == after.len() {
            return None;
        }
    }
    Some(found)
}

/// The data that `setAttribute` and `removeAttribute` write for `attributes`.
pub fn serialize_pseudo_attributes(attributes: &[(String, String)]) -> String {
    let mut out = String::new();
    for (name, value) in attributes {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(name);
        out.push_str("=\"");
        for c in value.chars() {
            match c {
                '&' => out.push_str("&amp;"),
                '"' => out.push_str("&quot;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                c => out.push(c),
            }
        }
        out.push('"');
    }
    out
}
