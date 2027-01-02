//! Provider abstraction for the sandbox side.
//!
//! The sandbox (and any other consumer) talks to content generation through
//! `ContentProvider`, never to a concrete service. Two families of impls are
//! planned:
//!
//! - [`LocalService`] (here): a `makepad-asset-ai` process on a LAN GPU box
//!   (or localhost), plain HTTP.
//! - Cloud providers (NOT implemented yet, by design): fal.ai, Replicate,
//!   hosted image APIs, etc. implement the same trait later — not everyone
//!   has local generator boxes, and local and cloud backends must stay
//!   interchangeable behind this one interface. A cloud impl maps
//!   `request`/`poll`/`fetch_artifact` onto the vendor's job API and
//!   translates its model catalog into `ModelInfoJson` entries.
//!
//! Everything here is blocking; callers on a UI thread should run providers
//! from a worker (the sandbox toolcall broker already does).

use crate::error::AssetAiError;
use crate::http_client::{http_fetch, http_fetch_no_redirect, HttpClientRequest, HttpClientResponse};
use crate::protocol::{
    ByeRequestJson, ByeResponseJson, GenerateRequestJson, HealthJson,
    JobStatusJson, KeepaliveRequestJson, KeepaliveResponseJson, ModelInfoJson, ModelsJson,
};
use crate::registry::Domain;
use makepad_micro_serde::{DeJson, SerJson};
use std::sync::{Arc, Mutex, OnceLock};

#[path = "client_submission.rs"]
mod submission;
#[cfg(test)]
#[path = "client_submission_tests.rs"]
mod submission_tests;

/// A strict session shares its redirect failure across discovery and the selected provider.
#[derive(Clone, Default)]
pub(crate) struct RequestPolicy {
    redirect_failure: Option<Arc<OnceLock<String>>>,
}

impl RequestPolicy {
    pub(crate) fn on_device() -> Self {
        Self { redirect_failure: Some(Arc::default()) }
    }

    pub(crate) fn is_on_device(&self) -> bool {
        self.redirect_failure.is_some()
    }

    pub(crate) fn check(&self) -> Result<(), String> {
        if let Some(reason) = self.redirect_failure.as_deref().and_then(OnceLock::get) {
            return Err(reason.clone());
        }
        Ok(())
    }

    pub(crate) fn check_on_device_url(url: &str) -> Result<(), AssetAiError> {
        let url = crate::http_client::parse_url(url)?;
        if url.https || url.host != "127.0.0.1" {
            return Err(AssetAiError::Http("on-device requests require an HTTP loopback node".into()));
        }
        Ok(())
    }

    pub(crate) fn fetch(&self, request: &HttpClientRequest) -> Result<HttpClientResponse, AssetAiError> {
        let Some(failure) = &self.redirect_failure else { return http_fetch(request); };
        self.check().map_err(AssetAiError::Http)?;
        // Machine records supply only a port. Check the resulting numeric origin again at I/O.
        Self::check_on_device_url(request.url)?;
        let response = http_fetch_no_redirect(request)?;
        if (300..400).contains(&response.status) {
            let reason = failure.get_or_init(|| {
                let why = format!("On-device request refused an HTTP {} redirect from the local node.", response.status);
                eprintln!("[ai-hub] {why}");
                why
            });
            return Err(AssetAiError::Http(reason.clone()));
        }
        Ok(response)
    }
}

impl submission::Transport for RequestPolicy {
    fn post(&mut self, url: &str, headers: &[(String, String)], body: &[u8]) -> Result<submission::Reply, AssetAiError> {
        if !self.is_on_device() {
            return submission::HttpTransport.post(url, headers, body);
        }
        let mut request = HttpClientRequest::post(url, "application/json", body);
        request.extra_headers = headers;
        let response = self.fetch(&request)?;
        // Reuse admission's strict framing and no-job checks with the single-hop response.
        // The HTTP client omits the reason phrase, so an empty 503 cannot authorize a retry.
        use std::io::Read;
        let mut head = format!("HTTP/1.1 {}\r\n", response.status);
        for (key, value) in response.headers {
            head.push_str(&format!("{key}: {value}\r\n"));
        }
        head.push_str("\r\n");
        submission::read_reply(&mut head.as_bytes().chain(response.body))
    }
}

/// One artifact fetched from a provider.
#[derive(Clone, Debug)]
pub struct ArtifactBytes {
    pub content_type: String,
    pub bytes: Vec<u8>,
}

pub trait ContentProvider {
    /// Service liveness + identity; cheap enough to poll for discovery.
    fn health(&self) -> Result<HealthJson, AssetAiError>;

    /// Model catalog with per-model state (absent/downloading/ready/loaded).
    fn list_models(&self) -> Result<Vec<ModelInfoJson>, AssetAiError>;

    /// Submits a generation and returns the job id. When `request.model` is
    /// empty the provider picks its first available model for `domain`.
    fn request(
        &self,
        domain: Domain,
        request: &GenerateRequestJson,
    ) -> Result<String, AssetAiError>;

    /// Submit once when a fleet router owns retries and may choose another peer.
    fn try_request(&self, domain: Domain, request: &GenerateRequestJson) -> Result<String, AssetAiError> {
        self.request(domain, request).map_err(|error| match error {
            // Providers also use Unavailable for domains they never implement.
            AssetAiError::Unavailable(why) if !AssetAiError::paused_model(&why)
                && !why.starts_with("admission-overloaded:") && why != "temporarily unavailable" => {
                AssetAiError::Backend(why)
            }
            other => other,
        })
    }

    /// Worker-side submission with cancellable pre-admission waiting. The
    /// default makes ONE request: untyped provider errors never justify replay.
    /// Once accepted, always return the job id, even if cancellation arrived
    /// during the POST, so the caller can relinquish that job immediately.
    fn request_pending(
        &self,
        domain: Domain,
        request: &GenerateRequestJson,
        cancelled: &dyn Fn() -> bool,
        _pending: &mut dyn FnMut(&str),
    ) -> Result<String, AssetAiError> {
        if cancelled() { return Err(AssetAiError::Cancelled); }
        self.request(domain, request)
    }

    /// Job progress: queued / running{stage, progress} / done{artifacts} /
    /// error.
    fn poll(&self, job_id: &str) -> Result<JobStatusJson, AssetAiError>;

    /// Downloads one artifact by id (from `JobStatusJson::artifacts`).
    fn fetch_artifact(&self, artifact_id: &str) -> Result<ArtifactBytes, AssetAiError>;

    /// Cancels a job (`POST /job/<id>/cancel`): a queued one is dropped, a
    /// running one unwinds at its next step. Providers without cancel
    /// report Unavailable.
    fn cancel(&self, job_id: &str) -> Result<JobStatusJson, AssetAiError> {
        let _ = job_id;
        Err(AssetAiError::Unavailable(
            "cancel not supported by this provider".to_string(),
        ))
    }

    /// Deletes a finished job's record and artifacts at the provider (`POST /job/<id>/discard`):
    /// the caller has its output and nothing of it should stay there.
    fn discard(&self, job_id: &str) -> Result<(), AssetAiError> {
        let _ = job_id;
        Err(AssetAiError::Unavailable("discard not supported by this provider".to_string()))
    }

    /// A person's cancel: the job stops and, once it has unwound, its model
    /// leaves the device (`{"free": true}`) unless other work wants it.
    /// Providers without it cancel plainly.
    fn cancel_freeing(&self, job_id: &str) -> Result<JobStatusJson, AssetAiError> {
        self.cancel(job_id)
    }

    /// Renews the origin lease for an in-flight job. Providers without
    /// leases need no special handling.
    fn keepalive(&self, job_id: &str) -> Result<(), AssetAiError> {
        let _ = job_id;
        Ok(())
    }

    /// Gracefully releases every lease this origin owns at the provider.
    fn bye(&self) -> Result<(), AssetAiError> {
        Ok(())
    }
}

/// `ContentProvider` over a `makepad-asset-ai` service at `base_url`,
/// e.g. `http://192.0.2.89:8765`.
pub struct LocalService {
    policy: RequestPolicy,
    base_url: String,
    auth_headers: Vec<(String, String)>,
    lease_origin: Mutex<Option<(String, u64)>>,
    capacity_wait: Option<std::sync::Arc<dyn Fn(std::time::Duration) -> bool + Send + Sync>>,
}

/// `https://host:port` given for a hub service is a fleet node.
pub fn mark_if_fleet(base_url: &str) {
    if let Ok(url) = crate::http_client::parse_url(base_url) {
        if url.https {
            makepad_network::fleet::id::mark_fleet_endpoint(&format!("{}:{}", url.host, url.port));
        }
    }
}

pub(crate) const MAX_JSON_BODY: usize = 4 * 1024 * 1024;
/// Generated artifacts (video!) can be large.
const MAX_ARTIFACT_BODY: usize = 1024 * 1024 * 1024;

impl LocalService {
    fn post_cancel(&self, job_id: &str, body: &[u8]) -> Result<JobStatusJson, AssetAiError> {
        let url = format!("{}/job/{job_id}/cancel", self.base_url);
        let response = self.policy.fetch(&self.post_request(&url, "application/json", body))?;
        let status = response.status;
        let body = response.read_body_to_vec(MAX_JSON_BODY)?;
        parse_json_body(status, &body, &url)
    }

    pub fn new(base_url: &str) -> Self {
        let base_url = base_url.trim_end_matches('/').to_string();
        // An https service is a fleet node (discovered, or configured by
        // URL): its TLS certificate is checked against the fleet root, and
        // the HTTP client adds this machine's proof for that certificate.
        mark_if_fleet(&base_url);
        Self {
            base_url,
            policy: RequestPolicy::default(),
            auth_headers: Vec::new(),
            lease_origin: Mutex::new(None),
            capacity_wait: None,
        }
    }

    #[cfg(feature = "speech")]
    pub(crate) fn with_policy(mut self, policy: RequestPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Retain queued work across confirmed capacity refusals until its owner cancels it.
    #[cfg(feature = "server")]
    pub(crate) fn wait_for_capacity(mut self, wait: impl Fn(std::time::Duration) -> bool + Send + Sync + 'static) -> Self {
        self.capacity_wait = Some(std::sync::Arc::new(wait));
        self
    }

    /// An explicit bearer for this service (tests; fleet nodes need none).
    pub fn with_secret(mut self, secret: impl Into<String>) -> Self {
        let secret = secret.into();
        self.auth_headers = Self::auth_headers(Some(&secret));
        self
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn auth_headers(secret: Option<&str>) -> Vec<(String, String)> {
        let Some(secret) = secret.map(str::trim) else {
            return Vec::new();
        };
        if secret.contains(['\r', '\n']) {
            return Vec::new();
        }
        vec![(
            "Authorization".to_string(),
            format!("Bearer {secret}"),
        )]
    }

    fn get_request<'a>(&'a self, url: &'a str) -> HttpClientRequest<'a> {
        let mut request = HttpClientRequest::get(url);
        request.extra_headers = &self.auth_headers;
        request
    }

    fn post_request<'a>(
        &'a self,
        url: &'a str,
        content_type: &'a str,
        body: &'a [u8],
    ) -> HttpClientRequest<'a> {
        let mut request = HttpClientRequest::post(url, content_type, body);
        request.extra_headers = &self.auth_headers;
        request
    }

    /// Every voice the node can speak with (`GET /voices`); an older node has no
    /// such route and the caller falls back to the built-in catalogue.
    pub fn list_voices(&self) -> Result<Vec<crate::protocol::VoiceJson>, AssetAiError> {
        Ok(self.get_json::<crate::protocol::VoicesJson>("/voices")?.voices)
    }

    fn get_json<T: DeJson>(&self, path: &str) -> Result<T, AssetAiError> {
        let url = format!("{}{}", self.base_url, path);
        let response = self.policy.fetch(&self.get_request(&url))?;
        let status = response.status;
        let body = response.read_body_to_vec(MAX_JSON_BODY)?;
        parse_json_body::<T>(status, &body, &url)
    }

    fn request_pending_using(
        &self,
        domain: Domain,
        request: &GenerateRequestJson,
        wait_for_admission: bool,
        cancelled: &dyn Fn() -> bool,
        pending: &mut dyn FnMut(&str),
        transport: &mut impl submission::Transport,
    ) -> Result<String, AssetAiError> {
        if cancelled() { return Err(AssetAiError::Cancelled); }
        if self.policy.is_on_device() && request.route.is_some() {
            return Err(AssetAiError::Params("on-device speech cannot delegate a job to the fleet".into()));
        }
        // Before anything is sent. Another hub may be asked to install the model, without a picture.
        let named = request.route_domain.as_deref().and_then(Domain::parse);
        let model = crate::registry::embedded_registry().find(&request.model).map(|spec| spec.domain);
        let private = [Some(domain), named, model].into_iter().flatten().any(Domain::stays_on_this_machine);
        let install = request.pull_only == Some(true) && !request.carries_media();
        if private && !install && (request.route.is_some() || !crate::hub_order::is_loopback(&self.base_url)) {
            return Err(AssetAiError::Params(format!("{} requests stay on this machine: not sent to {}", Domain::Face.as_str(), self.base_url)));
        }
        let mut request_with_model = None;
        // A routed request leaves the choice to the receiving hub, which picks across the fleet
        // (its `route_domain` names the domain); that hub need not have a model of its own.
        if request.model.is_empty() && request.route.is_none() {
            let models = self.list_models()?;
            let chosen = pick_unnamed_model(&models, domain)
                .ok_or_else(|| {
                    let why = format!("no available {} model on {}", domain.as_str(), self.base_url);
                    // A failed lookup precedes the POST. A routed attempt reserves
                    // Busy/Unavailable for an actual admission refusal.
                    if wait_for_admission { AssetAiError::Unavailable(why) } else { AssetAiError::Backend(why) }
                })?;
            let mut owned = request.clone();
            owned.model = chosen.id.clone();
            request_with_model = Some(owned);
        }
        let request = request_with_model.as_ref().unwrap_or(request);
        let url = format!("{}/generate", self.base_url);
        let body = request.serialize_json();
        let mut delay = std::time::Duration::from_millis(100);
        let mut waiting = false;
        let job_id = loop {
            if cancelled() { return Err(AssetAiError::Cancelled); }
            match submission::submit(&url, &self.auth_headers, body.as_bytes(), transport) {
                Ok(id) => break id,
                Err(error) => {
                    let safe = |text: &str| submission::safe_note(text, request, &self.auth_headers);
                    let error = match error {
                        AssetAiError::Busy => AssetAiError::Busy,
                        AssetAiError::Unavailable(reason) => AssetAiError::Unavailable(safe(&reason)),
                        other => return Err(AssetAiError::Http(safe(&format!("{url}: {other}")))),
                    };
                    if !wait_for_admission || request.queue_policy.as_deref() == Some("reject") { return Err(error); }
                    let note = safe(&format!("waiting for {url} admission: {error}"));
                    if !waiting { eprintln!("{note}"); waiting = true; }
                    pending(&note);
                    if let Some(wait) = &self.capacity_wait {
                        if !wait(delay) { return Err(AssetAiError::Cancelled); }
                    } else {
                        let wake = transport.now() + delay;
                        while transport.now() < wake {
                            if cancelled() { return Err(AssetAiError::Cancelled); }
                            transport.sleep(wake.saturating_duration_since(transport.now()).min(std::time::Duration::from_millis(50)));
                        }
                    }
                    delay = (delay * 2).min(std::time::Duration::from_secs(8));
                }
            }
        };
        *self.lease_origin.lock().unwrap_or_else(|e| e.into_inner()) = request
            .origin_key.as_ref().map(|key| (key.clone(), request.origin_epoch.unwrap_or(0)));
        Ok(job_id)
    }
}

fn parse_json_body<T: DeJson>(status: u16, body: &[u8], url: &str) -> Result<T, AssetAiError> {
    let text = std::str::from_utf8(body)
        .map_err(|_| AssetAiError::Http(format!("{url}: response is not utf-8")))?;
    if status == 409 {
        return Err(AssetAiError::Busy);
    }
    if status != 200 {
        // Error bodies are {"error": "..."} — surface the message.
        let message = crate::protocol::ErrorJson::deserialize_json_lenient(text)
            .map(|e| e.error)
            .unwrap_or_else(|_| text.to_string());
        return Err(AssetAiError::Http(format!("{url}: http {status}: {message}")));
    }
    T::deserialize_json_lenient(text)
        .map_err(|e| AssetAiError::Http(format!("{url}: bad response json: {e:?}")))
}

impl ContentProvider for LocalService {
    fn health(&self) -> Result<HealthJson, AssetAiError> {
        self.get_json("/health")
    }

    fn list_models(&self) -> Result<Vec<ModelInfoJson>, AssetAiError> {
        let models: ModelsJson = self.get_json("/models")?;
        Ok(models.models)
    }

    fn request(&self, domain: Domain, request: &GenerateRequestJson) -> Result<String, AssetAiError> {
        self.request_pending(domain, request, &|| false, &mut |_| {})
    }

    fn try_request(&self, domain: Domain, request: &GenerateRequestJson) -> Result<String, AssetAiError> {
        self.request_pending_using(domain, request, false, &|| false, &mut |_| {}, &mut self.policy.clone())
    }

    fn request_pending(
        &self, domain: Domain, request: &GenerateRequestJson,
        cancelled: &dyn Fn() -> bool, pending: &mut dyn FnMut(&str),
    ) -> Result<String, AssetAiError> {
        self.request_pending_using(domain, request, true, cancelled, pending, &mut self.policy.clone())
    }

    fn poll(&self, job_id: &str) -> Result<JobStatusJson, AssetAiError> {
        self.get_json(&format!("/job/{job_id}"))
    }

    fn cancel(&self, job_id: &str) -> Result<JobStatusJson, AssetAiError> {
        // The in-repo HttpServer 500s on body-less POSTs; send an empty object.
        self.post_cancel(job_id, b"{}")
    }

    fn cancel_freeing(&self, job_id: &str) -> Result<JobStatusJson, AssetAiError> {
        self.post_cancel(job_id, br#"{"free":true}"#)
    }

    fn discard(&self, job_id: &str) -> Result<(), AssetAiError> {
        let url = format!("{}/job/{job_id}/discard", self.base_url);
        let response = self.policy.fetch(&self.post_request(&url, "application/json", b"{}"))?;
        if response.status != 200 {
            return Err(AssetAiError::Http(format!("{url}: http {}", response.status)));
        }
        Ok(())
    }

    fn keepalive(&self, job_id: &str) -> Result<(), AssetAiError> {
        let Some((origin_key, origin_epoch)) = self
            .lease_origin
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        else {
            return Ok(());
        };
        let url = format!("{}/job/{job_id}/keepalive", self.base_url);
        let body = KeepaliveRequestJson {
            origin_key,
            origin_epoch,
        }
        .serialize_json();
        let response = self.policy.fetch(&self.post_request(&url, "application/json", body.as_bytes()))?;
        let status = response.status;
        let bytes = response.read_body_to_vec(MAX_JSON_BODY)?;
        let parsed: KeepaliveResponseJson = parse_json_body(status, &bytes, &url)?;
        if parsed.renewed {
            Ok(())
        } else {
            Err(AssetAiError::Unavailable(format!(
                "job {job_id} lease was not renewed: {}",
                parsed.reason.unwrap_or_else(|| "unknown reason".to_string())
            )))
        }
    }

    fn bye(&self) -> Result<(), AssetAiError> {
        let Some((origin_key, _)) = self
            .lease_origin
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        else {
            return Ok(());
        };
        let url = format!("{}/bye", self.base_url);
        let body = ByeRequestJson { origin_key }.serialize_json();
        let response = self.policy.fetch(&self.post_request(&url, "application/json", body.as_bytes()))?;
        let status = response.status;
        let bytes = response.read_body_to_vec(MAX_JSON_BODY)?;
        let _: ByeResponseJson = parse_json_body(status, &bytes, &url)?;
        Ok(())
    }

    fn fetch_artifact(&self, artifact_id: &str) -> Result<ArtifactBytes, AssetAiError> {
        let url = format!("{}/artifact/{artifact_id}", self.base_url);
        let response = self.policy.fetch(&self.get_request(&url))?;
        let status = response.status;
        let content_type = response
            .header("content-type")
            .unwrap_or("application/octet-stream")
            .to_string();
        let expected_sha256 = response.header("x-artifact-sha256").map(|s| s.to_string());
        let bytes = response.read_body_to_vec(MAX_ARTIFACT_BODY)?;
        if status != 200 {
            let _: () = parse_json_body::<crate::protocol::ErrorJson>(status, &bytes, &url)
                .map(|_| ())?;
            return Err(AssetAiError::Http(format!("{url}: http {status}")));
        }
        // Hash-verified handoff: when the service declared a digest, the
        // received bytes must match it — a truncated/corrupted relay fails
        // here explicitly instead of poisoning the next pipeline stage.
        if let Some(expected) = expected_sha256 {
            let actual = crate::sha256::sha256_hex(&bytes);
            if !actual.eq_ignore_ascii_case(expected.trim()) {
                return Err(AssetAiError::Http(format!(
                    "{url}: artifact sha256 mismatch: got {actual}, service declared {expected} — transfer corrupted"
                )));
            }
        }
        Ok(ArtifactBytes {
            content_type,
            bytes,
        })
    }
}

/// Verifies fetched artifact bytes against a job status artifact ref
/// (JSON-level counterpart of the transport header check — use it when the
/// bytes traveled through some other channel).
pub fn verify_artifact_bytes(
    bytes: &[u8],
    artifact: &crate::protocol::ArtifactRefJson,
) -> Result<(), AssetAiError> {
    if let Some(expected_len) = artifact.byte_len {
        if bytes.len() as u64 != expected_len {
            return Err(AssetAiError::Http(format!(
                "artifact {}: byte length mismatch: got {}, declared {expected_len}",
                artifact.id,
                bytes.len()
            )));
        }
    }
    if let Some(expected) = artifact.sha256.as_deref() {
        let actual = crate::sha256::sha256_hex(bytes);
        if !actual.eq_ignore_ascii_case(expected.trim()) {
            return Err(AssetAiError::Http(format!(
                "artifact {}: sha256 mismatch: got {actual}, declared {expected}",
                artifact.id
            )));
        }
    }
    Ok(())
}

/// The model an unnamed request of `domain` goes to: the first available one, else the first
/// paused one (it resumes for the job). A model that only a request naming it may get
/// ([`crate::fleet::is_explicit_only`], including registry opt-ins) is never picked.
fn pick_unnamed_model(models: &[ModelInfoJson], domain: Domain) -> Option<&ModelInfoJson> {
    let candidates = || {
        models.iter().filter(move |model| model.domain == domain.as_str() && !crate::fleet::is_explicit_only(model))
    };
    candidates().find(|model| model.available).or_else(|| {
        candidates().find(|model| model.unavailable_reason.as_deref().is_some_and(AssetAiError::paused_model))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_unnamed_upscale_skips_explicit_only() {
        let sr = ModelInfoJson::deserialize_json(
            r#"{"id":"kandinsky-imagesr-2","domain":"upscale","backend":"kandinsky-sr","available":true,"gated":false,"state":"loaded","explicit_only":true}"#
        ).unwrap();
        let esr = ModelInfoJson::deserialize_json(
            r#"{"id":"realesrgan-x4plus","domain":"upscale","backend":"upscale-native","available":true,"gated":false,"state":"ready"}"#
        ).unwrap();
        assert!(sr.serialize_json().contains(r#""explicit_only":true"#));
        assert!(!esr.serialize_json().contains("explicit_only"));
        let models = [sr, esr];
        assert_eq!(pick_unnamed_model(&models, Domain::Upscale).unwrap().id, "realesrgan-x4plus");
        assert!(pick_unnamed_model(&models[..1], Domain::Upscale).is_none());
    }

    fn music(id: &str, backend: &str, available: bool) -> ModelInfoJson {
        let json = format!(
            r#"{{"id":"{id}","domain":"music","backend":"{backend}","available":{available},"gated":false,"state":"ready"}}"#
        );
        ModelInfoJson::deserialize_json_lenient(&json).unwrap()
    }

    #[test]
    fn client_unnamed_music_request_never_picks_mrt3() {
        let mrt3 = music("mrt3-base", "mrt3", true);
        let synthetic = music("mrt3-test", "mrt3-test", true);
        let song = music("minimax-music3", "music3", true);

        // MRT3 alone: nothing to pick, the request fails instead of landing on it.
        assert!(pick_unnamed_model(&[mrt3.clone(), synthetic.clone()], Domain::Music).is_none());
        // MRT3 listed first: the ordinary music model is picked.
        let models = [mrt3.clone(), synthetic.clone(), song.clone()];
        assert_eq!(pick_unnamed_model(&models, Domain::Music).map(|m| m.id.as_str()), Some("minimax-music3"));

        // The paused fallback skips MRT3 too.
        let mut paused_mrt3 = mrt3.clone();
        paused_mrt3.available = false;
        paused_mrt3.unavailable_reason = Some("local-use: the host uses the GPU".to_string());
        let mut paused_song = song.clone();
        paused_song.available = false;
        paused_song.unavailable_reason = paused_mrt3.unavailable_reason.clone();
        assert!(paused_mrt3.unavailable_reason.as_deref().is_some_and(AssetAiError::paused_model), "fixture is a pause");
        assert!(pick_unnamed_model(&[paused_mrt3.clone()], Domain::Music).is_none());
        let models = [paused_mrt3, paused_song];
        assert_eq!(pick_unnamed_model(&models, Domain::Music).map(|m| m.id.as_str()), Some("minimax-music3"));
    }
}
