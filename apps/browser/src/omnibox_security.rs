//! Display policy only. Navigation and permission checks always use the parsed origin.
#![forbid(unsafe_code)]

use makepad_web_net::{Host, Url};

pub(crate) fn bidi(c: char) -> bool {
    matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

pub(crate) fn paste(input: &str) -> String {
    let clean: String = input.chars().filter(|&c| !bidi(c) && !c.is_control()).collect();
    let mut rest = clean.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    while let Some((scheme, tail)) = rest.split_once(':') {
        if !scheme.eq_ignore_ascii_case("javascript") && !scheme.eq_ignore_ascii_case("data") { break; }
        rest = tail.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
    }
    rest.to_owned()
}

// RFC 3492 section 6.2. Only decode DNS-sized A-labels. A successful decode
// must also round-trip through the network stack's IDNA parser.
fn decode_label(label: &str) -> Option<String> {
    if label.len() > 63 { return None; }
    let input = label.strip_prefix("xn--")?;
    let (ascii, delta) = input.rsplit_once('-').unwrap_or(("", input));
    let mut out: Vec<_> = ascii.chars().collect();
    let (mut n, mut i, mut bias) = (128u32, 0u32, 72u32);
    let mut bytes = delta.bytes().peekable();
    while bytes.peek().is_some() {
        let old = i;
        let mut weight = 1u32;
        for k in (36u32..).step_by(36) {
            let digit = match bytes.next()? {
                b @ b'a'..=b'z' => u32::from(b - b'a'),
                b @ b'0'..=b'9' => u32::from(b - b'0') + 26,
                _ => return None,
            };
            i = i.checked_add(weight.checked_mul(digit)?)?;
            let threshold = k.saturating_sub(bias).clamp(1, 26);
            if digit < threshold { break; }
            weight = weight.checked_mul(36 - threshold)?;
        }
        let count = out.len() as u32 + 1;
        let mut d = (i - old) / if old == 0 { 700 } else { 2 };
        d += d / count;
        bias = 0;
        while d > 455 { d /= 35; bias += 36; }
        bias += 36 * d / (d + 38);
        n = n.checked_add(i / count)?;
        i %= count;
        out.insert(i as usize, char::from_u32(n)?);
        i += 1;
    }
    let decoded: String = out.into_iter().collect();
    if decoded.is_ascii() || !displayable(&decoded) { return None; }
    let parsed = Url::parse(&format!("https://{decoded}.invalid/")).ok()?;
    (parsed.host()?.to_string() == format!("{label}.invalid")).then_some(decoded)
}

// Conservative subset of UTS #39. Unknown scripts, mixed labels, invisible
// marks and labels whose entire skeleton is ASCII stay in A-label form.
fn displayable(label: &str) -> bool {
    let mut scripts = 0u8;
    let mut ascii_skeleton = true;
    for c in label.chars() {
        scripts |= match c {
            '-' | '0'..='9' => 0,
            'a'..='z' | 'à'..='ö' | 'ø'..='ÿ' | 'ā'..='ž' | 'ß' => 1,
            'ά'..='ώ' => 2,
            'а'..='я' | 'ё' | 'і' | 'ї' | 'є' | 'ѕ' | 'ј' | 'ӏ' => 4,
            '\u{4e00}'..='\u{9fff}' | '\u{3041}'..='\u{3096}' | '\u{30a1}'..='\u{30fa}' => 8,
            '\u{ac00}'..='\u{d7a3}' => 16,
            _ => return false,
        };
        ascii_skeleton &= c.is_ascii() || "аесорхуіѕјӏкмтвнзгαεικνορτυχωıſł".contains(c);
    }
    scripts.count_ones() == 1 && !ascii_skeleton
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Address {
    pub text: String,
    pub warning: &'static str,
}

pub(crate) fn display(input: &str) -> Address {
    let clean: String = input.chars().filter(|&c| !bidi(c)).collect();
    let mut result = Address { text: clean, warning: "" };
    if !result.text.split_once(':').is_some_and(|(scheme, _)| {
        ["http", "https", "ftp", "ws", "wss"].iter().any(|s| scheme.eq_ignore_ascii_case(s))
    }) { return result; }
    let Ok(mut url) = Url::parse(&result.text) else { return result };
    let credentials = !url.username().is_empty() || !url.password().is_empty();
    result.warning = match (url.scheme(), credentials) {
        ("http", true) => "Not Secure · Login hidden",
        ("http", false) => "Not Secure",
        (_, true) => "Login hidden",
        _ => "",
    };
    if credentials {
        url.set_username("");
        url.set_password("");
    }
    let mut text = url.as_str();
    if let Some(Host::Domain(domain)) = url.host() {
        if matches!(url.scheme(), "http" | "https") && domain.contains("xn--") {
            let host = domain.split('.').map(|label| decode_label(label).unwrap_or_else(|| label.into()))
                .collect::<Vec<_>>().join(".");
            let start = url.scheme().len() + 3;
            text.replace_range(start..start + domain.len(), &host);
        }
    }
    result.text = text;
    result
}

/// Keep large inline documents out of the loading and link status labels.
pub(crate) fn status(input: &str) -> String {
    if input.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("data:")) {
        return "data:…".into();
    }
    display(input).text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_keeps_the_destination_visible() {
        assert_eq!(display("http://site.test/").warning, "Not Secure");
        assert_eq!(display("https://site.test/").warning, "");
        assert_eq!(display("about:blank").warning, "");
        assert_eq!(status("data:text/html,private"), "data:…");
        let address = display("https://user:pass@evil.example/a\u{202e}b\u{2066}");
        assert_eq!(address.text, "https://evil.example/ab");
        assert_eq!(address.warning, "Login hidden");
        assert_eq!(display("https://xn--bcher-kva.example/").text, "https://bücher.example/");
        for host in ["pаypal", "ѕсоре", "аррӏе"] {
            let shown = display(&format!("https://{host}.test/"));
            assert!(shown.text.starts_with("https://xn--"), "{shown:?}");
        }
        assert_eq!(paste(" \tJava\nScript:\u{202e}DATA: javascript:alert(1)"), "alert(1)");
        assert_eq!(paste("https://site.test/?q=data:"), "https://site.test/?q=data:");
    }
}
