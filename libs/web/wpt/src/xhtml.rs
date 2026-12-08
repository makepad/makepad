//! Serves an XHTML test (`.xht`, `.xhtml`) to the HTML parser.
//!
//! Most of CSS 2's tests are XHTML. The engine has one parser, HTML's, and
//! it reads three things differently from an XML parser: `<div />` opens an
//! element instead of closing it, `<![CDATA[` is text in a style sheet, and
//! an XHTML doctype may select quirks mode where an XML document is never in
//! it. [`xhtml_to_html`] rewrites exactly those, and nothing else.

/// Elements HTML closes by itself; every other `<name />` gets an end tag.
const VOID: &[&str] =
    &["area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source", "track", "wbr"];

/// The index of the `>` that ends the tag starting at `from`, skipping quoted attribute values.
fn tag_end(b: &[u8], from: usize) -> usize {
    let mut quote = None;
    for (i, &c) in b.iter().enumerate().skip(from) {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == b'"' || c == b'\'' => quote = Some(c),
            None if c == b'>' => return i,
            None => {}
        }
    }
    b.len().saturating_sub(1)
}

/// Where `needle` ends at or after `from`; the end of the text when it is missing.
fn after(src: &str, from: usize, needle: &str) -> usize {
    src[from..].find(needle).map_or(src.len(), |at| from + at + needle.len())
}

/// The five entities XML itself defines plus numeric character references (`&#...;` / `&#x...;`),
/// decoded for a style sheet or a script: HTML reads those elements as raw text, XML as character data.
fn decode_xml_entities(text: &str, out: &mut String) {
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let known = [("&lt;", '<'), ("&gt;", '>'), ("&amp;", '&'), ("&quot;", '"'), ("&apos;", '\'')];
        if let Some((name, c)) = known.iter().find(|(name, _)| rest.starts_with(name)) {
            out.push(*c);
            rest = &rest[name.len()..];
            continue;
        }
        if let Some(after_hash) = rest.strip_prefix("&#") {
            if let Some(semi) = after_hash.find(';') {
                let digits = &after_hash[..semi];
                let parsed = if let Some(hex) = digits.strip_prefix('x').or_else(|| digits.strip_prefix('X')) {
                    (!hex.is_empty()).then(|| u32::from_str_radix(hex, 16).ok()).flatten()
                } else {
                    (!digits.is_empty()).then(|| digits.parse::<u32>().ok()).flatten()
                };
                if let Some(ch) = parsed.filter(|&v| v > 0).and_then(char::from_u32) {
                    out.push(ch);
                    rest = &rest[2 + semi + 1..];
                    continue;
                }
            }
        }
        out.push('&');
        rest = &rest[1..];
    }
    out.push_str(rest);
}

/// Rewrites an XHTML document as the HTML that builds the same tree. Cost: one pass.
pub(crate) fn xhtml_to_html(src: &str) -> String {
    // XML 1.0 §4.3.3: strip leading UTF-8 BOM so it never becomes body text after `<!DOCTYPE html>`.
    let src = src.strip_prefix('\u{FEFF}').unwrap_or(src);
    let b = src.as_bytes();
    // An XML document is never in quirks mode, whatever its doctype.
    let mut out = String::with_capacity(src.len() + 32);
    out.push_str("<!DOCTYPE html>");
    // The raw-text element (`style`, `script`) the scan is inside.
    let mut raw: Option<String> = None;
    // XML allows direct text nodes inside `<head>` (styled `display: none`), whereas HTML5
    // treats non-whitespace text directly in `<head>` as an implicit `</head><body>`.
    let mut in_head = false;
    let mut head_child_depth: usize = 0;
    let mut i = 0;
    while i < b.len() {
        let rest = &src[i..];
        if rest.starts_with("<!--") {
            let end = after(src, i + 4, "-->");
            // A comment hides a style sheet's rules in XML; in HTML it would not.
            if raw.is_none() {
                out.push_str(&src[i..end]);
            }
            i = end;
        } else if rest.starts_with("<![CDATA[") {
            let end = after(src, i + 9, "]]>");
            let text = &src[i + 9..end.saturating_sub(3).max(i + 9)];
            if raw.is_some() {
                out.push_str(text);
            } else {
                out.push_str(&text.replace('&', "&amp;").replace('<', "&lt;"));
            }
            i = end;
        } else if rest.starts_with("<?") {
            i = after(src, i + 2, "?>");
        } else if rest.starts_with("<!") {
            // The doctype, with its internal subset if it has one.
            let close = tag_end(b, i);
            let subset = src[i..=close].find('[').map(|_| after(src, i, "]>"));
            i = subset.unwrap_or(close + 1);
        } else if b[i] == b'<' && b.get(i + 1).is_some_and(|c| c.is_ascii_alphabetic() || *c == b'/') {
            let end = tag_end(b, i);
            let tag = &src[i..=end];
            let closing = tag.starts_with("</");
            let name_start = 1 + usize::from(closing);
            let raw_name: &str = tag[name_start..]
                .split(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
                .next()
                .unwrap_or("");
            // Strip XML `svg:` namespace prefix (`xmlns:svg="http://www.w3.org/2000/svg"`) so the
            // HTML5 parser enters SVG foreign content rather than creating unknown `svg:*` elements.
            let stripped_tag = raw_name.strip_prefix("svg:").or_else(|| raw_name.strip_prefix("SVG:"));
            let local_name = stripped_tag.unwrap_or(raw_name);
            let name = local_name.to_ascii_lowercase();
            let emit_tag = |out: &mut String, text: &str| {
                if stripped_tag.is_some() {
                    out.push_str(&text[..name_start]);
                    out.push_str(&text[name_start + 4..]);
                } else {
                    out.push_str(text);
                }
            };
            if closing {
                if raw.as_deref() == Some(name.as_str()) {
                    raw = None;
                }
                if name == "head" {
                    in_head = false;
                    head_child_depth = 0;
                } else if in_head && !VOID.contains(&name.as_str()) {
                    head_child_depth = head_child_depth.saturating_sub(1);
                }
                emit_tag(&mut out, tag);
            } else if let Some(open) = tag.strip_suffix("/>") {
                emit_tag(&mut out, open.trim_end());
                out.push('>');
                if !VOID.contains(&name.as_str()) {
                    out.push_str("</");
                    out.push_str(local_name);
                    out.push('>');
                }
            } else {
                emit_tag(&mut out, tag);
                if name == "head" {
                    in_head = true;
                    head_child_depth = 0;
                } else if in_head && !VOID.contains(&name.as_str()) {
                    head_child_depth += 1;
                }
                if matches!(name.as_str(), "style" | "script") {
                    raw = Some(name);
                }
            }
            i = end + 1;
        } else {
            // `<` is one byte, so the text ends on a character boundary.
            let end = b[i + 1..].iter().position(|c| *c == b'<').map_or(b.len(), |at| i + 1 + at);
            if raw.is_some() {
                decode_xml_entities(&src[i..end], &mut out);
            } else if in_head && head_child_depth == 0 {
                if src[i..end].bytes().all(|c| c.is_ascii_whitespace()) {
                    out.push_str(&src[i..end]);
                }
            } else {
                out.push_str(&src[i..end]);
            }
            i = end;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xhtml_reads_as_the_same_tree_in_html() {
        let page = "<?xml version=\"1.0\"?>\n<!DOCTYPE html PUBLIC \"-//W3C//DTD XHTML 1.0 Transitional//EN\" \"x.dtd\">\
            <html xmlns=\"http://www.w3.org/1999/xhtml\"><head><link rel=\"match\" href=\"a/>b.xht\" />\
            <style type=\"text/css\"><![CDATA[\n div > p { color: green }\n]]></style>\
            <style><!-- p { color: red } -->p:before { content: \"&lt;&amp;&bogus;\" }</style></head>\
            <body><div class=\"a\" /><p title='1 > 0'>caf\u{e9} <![CDATA[a < b & c]]><br /><span/></p><!-- <div /> --></body></html>";
        let html = xhtml_to_html(page);
        assert_eq!(html, "<!DOCTYPE html>\n\
            <html xmlns=\"http://www.w3.org/1999/xhtml\"><head><link rel=\"match\" href=\"a/>b.xht\">\
            <style type=\"text/css\">\n div > p { color: green }\n</style>\
            <style>p:before { content: \"<&&bogus;\" }</style></head>\
            <body><div class=\"a\"></div><p title='1 > 0'>caf\u{e9} a &lt; b &amp; c<br><span></span></p><!-- <div /> --></body></html>");
        // Cut-off input ends the scan, never a panic.
        for cut in ["<div", "<![CDATA[x", "<!-- x", "<?xml", "<!DOCTYPE html [ <!ENTITY a 'b'>", "<p title=\"x", "\u{e9}<"] {
            let _ = xhtml_to_html(cut);
        }
        assert_eq!(xhtml_to_html("<!DOCTYPE html [ <!ENTITY a 'b'> ]><p />"), "<!DOCTYPE html><p></p>");
        assert_eq!(xhtml_to_html("\u{FEFF}<!DOCTYPE html><html/>"), "<!DOCTYPE html><html></html>");
        assert_eq!(
            xhtml_to_html("<head><style>:lin&#x212a; { content: \"&#65;\"; }</style>/* stray */</head><body></body>"),
            "<!DOCTYPE html><head><style>:lin\u{212a} { content: \"A\"; }</style></head><body></body>"
        );
    }
}
