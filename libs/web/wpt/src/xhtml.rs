#![forbid(unsafe_code)]

//! Serves an XHTML test (`.xht`, `.xhtml`) to the HTML parser.
//!
//! Most of CSS 2's tests are XHTML. The engine has one parser, HTML's, and
//! it reads three things differently from an XML parser: `<div />` opens an
//! element instead of closing it, `<![CDATA[` is text in a style sheet, and
//! an XHTML doctype may select quirks mode where an XML document is never in
//! it. [`xhtml_to_html_bytes`] rewrites exactly those, and nothing else.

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

fn find(text: &[u8], needle: &[u8]) -> Option<usize> {
    text.windows(needle.len()).position(|w| w == needle)
}

fn after(src: &[u8], from: usize, needle: &[u8]) -> usize {
    find(&src[from..], needle).map_or(src.len(), |at| from + at + needle.len())
}

// XML raw text decodes entities. Literal text stays in the transport encoding.
fn decode_xml_entities(mut text: &[u8], out: &mut Vec<u8>) {
    while let Some(at) = text.iter().position(|c| *c == b'&') {
        out.extend_from_slice(&text[..at]);
        text = &text[at..];
        let known: &[(&[u8], u8)] = &[(b"&lt;", b'<'), (b"&gt;", b'>'), (b"&amp;", b'&'),
            (b"&quot;", b'"'), (b"&apos;", 39)];
        if let Some((name, c)) = known.iter().find(|(name, _)| text.starts_with(name)) {
            out.push(*c);
            text = &text[name.len()..];
            continue;
        }
        if let Some(digits) = text.strip_prefix(b"&#") {
            let (radix, digits) = match digits.first() {
                Some(b'x' | b'X') => (16, &digits[1..]),
                _ => (10, digits),
            };
            let n = digits.iter().take_while(|c| (**c as char).is_digit(radix)).count();
            if digits.get(n) == Some(&b';') {
                let ch = std::str::from_utf8(&digits[..n]).ok().and_then(|s| u32::from_str_radix(s, radix).ok())
                    .filter(|&v| v != 0).and_then(char::from_u32);
                if let Some(ch) = ch {
                    out.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
                    text = &digits[n+1..];
                    continue;
                }
            }
        }
        out.push(b'&');
        text = &text[1..];
    }
    out.extend_from_slice(text);
}

/// Rewrites an XHTML document as the HTML that builds the same tree. Cost: one pass.
pub(crate) fn xhtml_to_html_bytes(src: &[u8]) -> Vec<u8> {
    // XML 1.0 §4.3.3: strip leading UTF-8 BOM so it never becomes body text after `<!DOCTYPE html>`.
    let b = src.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(src);
    // An XML document is never in quirks mode, whatever its doctype.
    let mut out = Vec::with_capacity(src.len() + 32);
    out.extend_from_slice(b"<!DOCTYPE html>");
    // The raw-text element (`style`, `script`) the scan is inside.
    let mut raw: Option<Vec<u8>> = None;
    // XML allows direct text nodes inside `<head>` (styled `display: none`), whereas HTML5
    // treats non-whitespace text directly in `<head>` as an implicit `</head><body>`.
    let mut in_head = false;
    let mut head_child_depth: usize = 0;
    let mut i = 0;
    while i < b.len() {
        let rest = &b[i..];
        if rest.starts_with(b"<!--") {
            let end = after(b, i + 4, b"-->");
            // A comment hides a style sheet's rules in XML; in HTML it would not.
            if raw.is_none() {
                out.extend_from_slice(&b[i..end]);
            }
            i = end;
        } else if rest.starts_with(b"<![CDATA[") {
            let end = after(b, i + 9, b"]]>");
            let text = &b[i + 9..end.saturating_sub(3).max(i + 9)];
            if raw.is_some() {
                out.extend_from_slice(text);
            } else {
                for &c in text { match c { b'&' => out.extend_from_slice(b"&amp;"), b'<' => out.extend_from_slice(b"&lt;"), c => out.push(c) } }
            }
            i = end;
        } else if rest.starts_with(b"<?") {
            i = after(b, i + 2, b"?>");
        } else if rest.starts_with(b"<!") {
            // The doctype, with its internal subset if it has one.
            let close = tag_end(b, i);
            let subset = b[i..=close].contains(&b'[').then(|| after(b, i, b"]>"));
            i = subset.unwrap_or(close + 1);
        } else if b[i] == b'<' && b.get(i + 1).is_some_and(|c| c.is_ascii_alphabetic() || *c == b'/') {
            let end = tag_end(b, i);
            let tag = &b[i..=end];
            let closing = tag.starts_with(b"</");
            let name_start = 1 + usize::from(closing);
            let raw_name: &[u8] = tag[name_start..]
                .split(|c| c.is_ascii_whitespace() || *c == b'/' || *c == b'>')
                .next()
                .unwrap_or(b"");
            // Strip XML `svg:` namespace prefix (`xmlns:svg="http://www.w3.org/2000/svg"`) so the
            // HTML5 parser enters SVG foreign content rather than creating unknown `svg:*` elements.
            let stripped_tag = raw_name.strip_prefix(b"svg:").or_else(|| raw_name.strip_prefix(b"SVG:"));
            let local_name = stripped_tag.unwrap_or(raw_name);
            let name = local_name.to_ascii_lowercase();
            let emit_tag = |out: &mut Vec<u8>, text: &[u8]| {
                if stripped_tag.is_some() {
                    out.extend_from_slice(&text[..name_start]);
                    out.extend_from_slice(&text[name_start + 4..]);
                } else {
                    out.extend_from_slice(text);
                }
            };
            if closing {
                if raw.as_deref() == Some(name.as_slice()) {
                    raw = None;
                }
                if name == b"head" {
                    in_head = false;
                    head_child_depth = 0;
                } else if in_head && !VOID.iter().any(|v| v.as_bytes() == name) {
                    head_child_depth = head_child_depth.saturating_sub(1);
                }
                emit_tag(&mut out, tag);
            } else if let Some(open) = tag.strip_suffix(b"/>") {
                emit_tag(&mut out, open.trim_ascii_end());
                out.push(b'>');
                if !VOID.iter().any(|v| v.as_bytes() == name) {
                    out.extend_from_slice(b"</");
                    out.extend_from_slice(local_name);
                    out.push(b'>');
                }
            } else {
                emit_tag(&mut out, tag);
                if name == b"head" {
                    in_head = true;
                    head_child_depth = 0;
                } else if in_head && !VOID.iter().any(|v| v.as_bytes() == name) {
                    head_child_depth += 1;
                }
                if matches!(name.as_slice(), b"style" | b"script") {
                    raw = Some(name);
                }
            }
            i = end + 1;
        } else {
            // `<` is one byte, so the text ends on a character boundary.
            let end = b[i + 1..].iter().position(|c| *c == b'<').map_or(b.len(), |at| i + 1 + at);
            if raw.is_some() {
                decode_xml_entities(&b[i..end], &mut out);
            } else if in_head && head_child_depth == 0 {
                if b[i..end].iter().all(u8::is_ascii_whitespace) {
                    out.extend_from_slice(&b[i..end]);
                }
            } else {
                out.extend_from_slice(&b[i..end]);
            }
            i = end;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn xhtml_to_html(src: &str) -> String { String::from_utf8(xhtml_to_html_bytes(src.as_bytes())).unwrap() }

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
