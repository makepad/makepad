//! The live browser supplies the fallback title used by the tab strip.
#![forbid(unsafe_code)]

pub(crate) use makepad_web_agent::mcp::*;

pub(super) fn display_title(title: &str, url: &str) -> String {
    // Tab::display_title falls back to the raw authority (which can include userinfo).
    if title == url || crate::tabs::host_of(url).as_deref() == Some(title) {
        return display_url(url);
    }
    makepad_web_runtime::sanitize_untrusted(title, 256)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn browser_manifest_validates() {
        manifest().validate().unwrap();
    }
    #[test]
    fn navigation_checks_the_canonical_host() {
        for url in ["about:blank", "https://example.test/a@b?q=x#y", "http://192.0.2.1:8080/",
            "https://[2001:db8::1]/", "https://[::ffff:192.0.2.1]/", "https://localhost.example.test/"] {
            assert!(allowed_url(url), "{url}");
        }
        for url in ["file:///etc/passwd", "javascript:alert(1)", "data:text/plain,no", "http:///example.test",
            "http://user:pass@example.test", "https://@example.test", "http://example.test:65536/",
            "http://localhost", "https://sub.LOCALHOST.:443", "http://loc%61lhost", "http://metadata.google.internal",
            "http://127.9.8.7", "http://127.1", "http://0177.1", "http://0x7f000001", "http://2130706433",
            "http://%31%32%37.0.0.1", "http://0.1.2.3", "http://169.254.169.254", "http://10.77.0.1",
            "http://172.16.77.1", "http://192.168.77.1", "http://[::]", "http://[::1]", "http://[fe80::1]",
            "http://[febf::1]", "http://[fc00::1]", "http://[fd00::1]", "http://[::ffff:127.0.0.1]",
            "http://[::ffff:a9fe:a9fe]", "http://[::ffff:10.77.0.1]"] {
            assert!(!allowed_url(url), "{url}");
        }
    }
}
