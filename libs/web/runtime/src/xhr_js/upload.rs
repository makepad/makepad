//! An XMLHttpRequest with listeners on its upload target sets Fetch's
//! use-CORS-preflight flag, even for an otherwise safelisted request.
use makepad_web_net::{cors::check_origin, CredentialsMode, FetchMetadata, FetchRequest, FetchResponse,
    NetError, NetLimits, NetTransport, Origin, RawHttpRequest, RawHttpResponse, SharedFetchClient};
use std::sync::atomic::{AtomicBool, Ordering};

/// One fetch (including redirects), on its worker. Fetch still constructs the
/// wire requests, validates ordinary preflights, selects cookies and filters
/// responses. Only a cross-origin hop lacking its own preflight needs work.
pub(crate) fn fetch<T: NetTransport>(client: &SharedFetchClient<T>, request: FetchRequest,
    meta: FetchMetadata) -> Result<FetchResponse, NetError> {
    let transport = UploadTransport {
        transport: &client.transport, origin: request.origin.clone().ok_or(NetError::Cors)?,
        credentials: request.credentials, preflight_sent: AtomicBool::new(false),
    };
    SharedFetchClient::with_cookies_and_profile(transport, client.limits.clone(),
        client.cookies.clone(), client.profile.clone()).fetch_with_meta(request, meta)
}

struct UploadTransport<'a, T> {
    transport: &'a T,
    origin: Origin,
    credentials: CredentialsMode,
    preflight_sent: AtomicBool,
}

impl<T: NetTransport> NetTransport for UploadTransport<'_, T> {
    fn round_trip(&self, req: &RawHttpRequest, limits: &NetLimits) -> Result<RawHttpResponse, NetError> {
        let header = |name| req.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str());
        if req.method == "OPTIONS" && header("access-control-request-method").is_some() {
            self.preflight_sent.store(true, Ordering::Relaxed);
        } else if !self.preflight_sent.swap(false, Ordering::Relaxed) {
            // Fetch supplies Origin on every CORS hop, including after a
            // redirect taints the origin. A same-origin POST also carries it.
            if let Some(origin) = header("origin").filter(|origin| *origin != req.url.origin().to_string()) {
                let mut headers = vec![("Access-Control-Request-Method".into(), req.method.clone()),
                    ("Accept".into(), "*/*".into())];
                for (k, v) in &req.headers {
                    if ["origin", "user-agent", "accept-language", "sec-fetch-mode", "sec-fetch-site", "sec-fetch-dest"]
                        .iter().any(|name| k.eq_ignore_ascii_case(name)) {
                        headers.push((k.clone(), v.clone()));
                    }
                }
                let preflight = RawHttpRequest { method: "OPTIONS".into(), url: req.url.clone(), headers, body: vec![] };
                let response = self.transport.round_trip(&preflight, limits)?;
                if !(200..300).contains(&response.status) { return Err(NetError::Cors); }
                let origin = if origin == "null" { Origin::opaque() } else { self.origin.clone() };
                check_origin(&response.headers, &origin, self.credentials)?;
            }
        }
        self.transport.round_trip(req, limits)
    }
}
