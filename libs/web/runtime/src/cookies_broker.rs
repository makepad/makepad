#![forbid(unsafe_code)]
//! Script cookies for site processes: `document.cookie` and the Cookie Store API answered from
//! the host's jar. The jar belongs to the browser context; the host supplies the asking
//! document's origin and top-level site, so a site reaches only cookies of its own origin in
//! its own partition. The jar keeps HttpOnly cookies from script, Secure ones from insecure
//! documents and decides SameSite against the host's top-level site.
use crate::process_transport::{invalid, Caller, WireIn, WireOut};
use crate::SiteError;
use makepad_web_net::{SameSite, SharedCookieJar, Url};
use std::sync::Arc;

pub(crate) const COOKIE_OP: u8 = 50;

const GET: u8 = 0;
const SET: u8 = 1;
const LIST: u8 = 2;

type Result<T> = std::result::Result<T, SiteError>;

/// One cookie as script may see it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptCookieInfo {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    pub expires: Option<i64>,
    pub secure: bool,
    pub same_site: SameSite,
    pub partitioned: bool,
}

#[derive(Default)]
pub(crate) struct CookieBroker;

impl CookieBroker {
    /// Answers one request against `jar`. Without a jar the context keeps no cookies.
    pub(crate) fn call(&self, jar: Option<&SharedCookieJar>, caller: &Caller, bytes: &[u8]) -> Result<Vec<u8>> {
        let mut input = WireIn::new(bytes);
        let op = input.u8()?;
        let url = Url::parse(input.str()?).map_err(|_| invalid())?;
        // The document names its own URL for path matching, never another origin.
        if !matches!(url.scheme(), "http" | "https") || url.origin() != caller.origin {
            return Err(SiteError::Disconnected);
        }
        let top = caller.top_level();
        let mut out = WireOut::default();
        match op {
            GET => {
                input.end()?;
                let text = jar.map(|jar| jar.lock().unwrap_or_else(|e| e.into_inner()).document_cookie(&url, &top)).unwrap_or_default();
                out.str(&text);
            }
            SET => {
                let field = input.str()?;
                input.end()?;
                let stored = jar.is_some_and(|jar| {
                    let stored = jar.lock().unwrap_or_else(|e| e.into_inner()).set_document_cookie(&url, &top, field);
                    jar.flush_soon();
                    stored
                });
                out.bool(stored);
            }
            LIST => {
                input.end()?;
                let cookies = jar.map(|jar| jar.lock().unwrap_or_else(|e| e.into_inner()).document_cookies(&url, &top)).unwrap_or_default();
                // The jar's script view already leaves out HttpOnly cookies.
                out.u32(cookies.len() as u32);
                for cookie in &cookies {
                    out.str(&cookie.name).str(&cookie.value).str(&cookie.domain).str(&cookie.path);
                    out.bool(cookie.expires.is_some()).u64(cookie.expires.unwrap_or_default() as u64).bool(cookie.secure);
                    out.u8(match cookie.same_site { SameSite::Strict => 0, SameSite::Lax => 1, SameSite::None => 2 });
                    out.bool(cookie.partition_key.is_some());
                }
            }
            _ => return Err(invalid()),
        }
        out.finish()
    }
}

/// A site's cookie access through its broker channel.
pub struct CookieClient {
    exchange: Arc<dyn Fn(u8, Vec<u8>) -> Result<Vec<u8>> + Send + Sync>,
}

impl CookieClient {
    pub fn new(exchange: Arc<dyn Fn(u8, Vec<u8>) -> Result<Vec<u8>> + Send + Sync>) -> Self { Self { exchange } }

    fn ask(&self, op: u8, url: &Url, field: Option<&str>) -> Result<Vec<u8>> {
        let mut out = WireOut::default();
        out.u8(op).str(&url.as_str());
        if let Some(field) = field { out.str(field); }
        (self.exchange)(COOKIE_OP, out.finish()?)
    }

    /// `document.cookie` of the document at `url`. A refused request reads as no cookies.
    pub fn document_cookie(&self, url: &Url) -> String {
        self.ask(GET, url, None).ok().and_then(|bytes| {
            let mut input = WireIn::new(&bytes);
            let text = input.str().ok()?.to_owned();
            input.end().ok().map(|_| text)
        }).unwrap_or_default()
    }

    pub fn set_document_cookie(&self, url: &Url, field: &str) -> bool {
        self.ask(SET, url, Some(field)).ok().is_some_and(|bytes| bytes == [1])
    }

    pub fn script_cookies(&self, url: &Url) -> Vec<ScriptCookieInfo> {
        let decode = |bytes: &[u8]| -> Result<Vec<ScriptCookieInfo>> {
            let mut input = WireIn::new(bytes);
            let cookies = (0..input.count(23)?).map(|_| -> Result<ScriptCookieInfo> {
                let (name, value, domain, path) = (input.str()?.into(), input.str()?.into(), input.str()?.into(), input.str()?.into());
                let expires = if input.bool()? { Some(input.u64()? as i64) } else { input.u64().map(|_| None)? };
                let secure = input.bool()?;
                let same_site = match input.u8()? { 0 => SameSite::Strict, 1 => SameSite::Lax, 2 => SameSite::None, _ => return Err(invalid()) };
                Ok(ScriptCookieInfo { name, value, domain, path, expires, secure, same_site, partitioned: input.bool()? })
            }).collect::<Result<Vec<_>>>()?;
            input.end()?;
            Ok(cookies)
        };
        self.ask(LIST, url, None).and_then(|bytes| decode(&bytes)).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AuthenticatedPeer, BrowserContextId, ProcessIncarnation};
    use makepad_web_net::origin::StorageKey;

    fn caller(url: &str, top: Option<&str>) -> Caller {
        let origin = Url::parse(url).unwrap().origin();
        let partition = top.and_then(|top| StorageKey::from_origins(&Url::parse(top).unwrap().origin(), &origin))
            .unwrap_or_else(|| StorageKey::from(&origin));
        Caller { peer: AuthenticatedPeer { context_id: BrowserContextId(1), process_incarnation: ProcessIncarnation(5) },
            wire: 1, origin, partition, activation: None }
    }

    fn client(jar: Arc<SharedCookieJar>, caller: Caller) -> CookieClient {
        CookieClient::new(Arc::new(move |kind, bytes| {
            assert_eq!(kind, COOKIE_OP);
            CookieBroker.call(Some(&jar), &caller, &bytes)
        }))
    }

    #[test]
    fn cookies_round_trip_per_origin_and_partition_and_keep_http_only_from_script() {
        let jar = Arc::new(SharedCookieJar::in_memory());
        let a = Url::parse("https://a.test/app").unwrap();
        let site_a = client(jar.clone(), caller("https://a.test/", None));
        assert!(site_a.set_document_cookie(&a, "theme=dark; Path=/"));
        assert!(!site_a.set_document_cookie(&a, "sid=forged; HttpOnly"), "script never sets an HttpOnly cookie");
        jar.lock().unwrap().set_cookie_from_response(&a, &a.origin(), "sid=host; HttpOnly; Secure; Path=/");
        assert_eq!(site_a.document_cookie(&a), "theme=dark");
        let listed = site_a.script_cookies(&a);
        assert_eq!(listed.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["theme"]);
        assert!(jar.lock().unwrap().cookie_header_for_request(&a, &a.origin()).contains("sid=host"), "the network still sends it");

        // Another origin, in another process or the same, never names a.test.
        let site_b = client(jar.clone(), caller("https://b.test/", None));
        assert_eq!(site_b.document_cookie(&a), "");
        assert!(!site_b.set_document_cookie(&a, "theme=light"));
        assert_eq!(site_a.document_cookie(&a), "theme=dark");
        let insecure = client(jar.clone(), caller("http://a.test/", None));
        assert!(!insecure.set_document_cookie(&Url::parse("http://a.test/").unwrap(), "token=1; Secure"));

        // A frame of b.test under a.test keeps its partitioned cookie to that top-level site.
        let b = Url::parse("https://b.test/frame").unwrap();
        let framed = client(jar.clone(), caller("https://b.test/", Some("https://a.test/")));
        assert!(framed.set_document_cookie(&b, "chip=1; Secure; SameSite=None; Partitioned; Path=/"));
        assert_eq!(framed.document_cookie(&b), "chip=1");
        assert!(framed.script_cookies(&b).iter().any(|c| c.partitioned && c.same_site == SameSite::None));
        assert_eq!(site_b.document_cookie(&b), "", "the partitioned cookie stays under its top-level site");
        let opaque = client(jar, Caller { origin: makepad_web_net::Origin::opaque(), ..caller("https://a.test/", None) });
        assert_eq!(opaque.document_cookie(&a), "");
    }
}
