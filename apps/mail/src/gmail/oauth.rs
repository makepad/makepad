//! Google sign-in for a native app (RFC 8252): the system browser, a
//! single-use listener on 127.0.0.1, PKCE with S256 and a checked `state`;
//! then the token calls, and one manager that refreshes the access token
//! for every request of the account.
use super::{
    encoding::{base64url_encode_nopad, constant_time_eq, form_encode, percent_decode_query},
    GmailError,
};
use crate::credentials::{token_store_key, CredentialError, CredentialStore, SecretString};
use makepad_network::blocking_http::{request_no_redirect, CancelToken, Error as HttpError, Limits, Request, Response};
use makepad_strict_json::{parse, Value};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};

pub const GMAIL_SCOPES: &str =
    "https://www.googleapis.com/auth/gmail.modify https://www.googleapis.com/auth/userinfo.email";
pub const REQUIRED_GMAIL_SCOPE: &str = "https://www.googleapis.com/auth/gmail.modify";
pub const MAIL_USER_AGENT: &str = "MakepadMail/0.1";
pub const PROACTIVE_REFRESH_MARGIN_SECS: i64 = 300;
/// How long the sign-in waits for the browser to come back.
pub const CALLBACK_TIMEOUT: Duration = Duration::from_secs(180);

const SOCKET_DEADLINE: Duration = Duration::from_secs(5);
const MAX_CALLBACK_HEAD: usize = 16 * 1024;
const TOKEN_TIMEOUT: Duration = Duration::from_secs(30);
const REVOKE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OAuthError {
    /// The system gave no random bytes.
    Random,
    /// The loopback listener could not be opened.
    Listen(String),
    Cancelled,
    TimedOut,
    /// The callback's `state` was not this sign-in's.
    StateMismatch,
    /// The person pressed Cancel on Google's page.
    UserDenied,
    /// Google ended the sign-in with this error code.
    ProviderError(String),
    InvalidCallback(String),
    Network(String),
    InvalidResponse(String),
    /// The Gmail permission was not granted.
    MissingRequiredScope,
    MissingRefreshToken,
    /// The grant or the client is no longer accepted: sign in again.
    InvalidGrant(String),
    Rejected { status: u16, error: String },
}

impl std::fmt::Display for OAuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OAuthError::Random => f.write_str("The system gave no random numbers for a safe sign-in"),
            OAuthError::Listen(text) => write!(f, "Cannot listen for the sign-in on this computer: {text}"),
            OAuthError::Cancelled => f.write_str("Sign-in cancelled"),
            OAuthError::TimedOut => f.write_str("The sign-in was not finished in the browser in time"),
            OAuthError::StateMismatch => f.write_str("The sign-in answer did not belong to this request. Try again."),
            OAuthError::UserDenied => f.write_str("Access was not granted in the browser"),
            OAuthError::ProviderError(code) => write!(f, "Google ended the sign-in: {code}"),
            OAuthError::InvalidCallback(text) => write!(f, "The sign-in answer was incomplete: {text}"),
            OAuthError::Network(text) => write!(f, "Cannot reach Google: {text}"),
            OAuthError::InvalidResponse(text) => write!(f, "Unexpected answer from Google: {text}"),
            OAuthError::MissingRequiredScope => f.write_str(
                "Mail was not given permission to read and change Gmail. Sign in again and leave the Gmail box ticked.",
            ),
            OAuthError::MissingRefreshToken => {
                f.write_str("Google did not grant offline access. Sign in again and approve the request.")
            }
            OAuthError::InvalidGrant(code) => write!(f, "Google no longer accepts this sign-in ({code})"),
            OAuthError::Rejected { status, error } => write!(f, "Google refused the request (HTTP {status} {error})"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct OAuthEndpoints {
    pub auth_url: String,
    pub token_url: String,
    pub revoke_url: String,
}

impl Default for OAuthEndpoints {
    fn default() -> Self {
        Self {
            auth_url: "https://accounts.google.com/o/oauth2/v2/auth".into(),
            token_url: "https://oauth2.googleapis.com/token".into(),
            revoke_url: "https://oauth2.googleapis.com/revoke".into(),
        }
    }
}

#[derive(Clone)]
pub struct OAuthClientConfig {
    pub client_id: String,
    pub client_secret: Option<SecretString>,
    pub endpoints: OAuthEndpoints,
}

impl std::fmt::Debug for OAuthClientConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthClientConfig")
            .field("client_id", &self.client_id)
            .field("client_secret", &self.client_secret.as_ref().map(|_| "[REDACTED]"))
            .field("endpoints", &self.endpoints)
            .finish()
    }
}

#[derive(Clone)]
pub struct OAuthTokens {
    pub access_token: SecretString,
    pub refresh_token: SecretString,
    pub expires_at_unix: i64,
    pub refresh_margin_secs: i64,
    pub scope: String,
}

impl std::fmt::Debug for OAuthTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthTokens")
            .field("access_token", &"[REDACTED]")
            .field("refresh_token", &"[REDACTED]")
            .field("expires_at_unix", &self.expires_at_unix)
            .field("scope", &self.scope)
            .finish()
    }
}

fn json_string(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

impl OAuthTokens {
    /// The one blob kept in credential storage for an account.
    pub fn to_secret_json(&self) -> SecretString {
        let mut out = String::with_capacity(
            160 + self.access_token.as_str().len() + self.refresh_token.as_str().len() + self.scope.len(),
        );
        out.push_str("{\"refresh_token\":");
        json_string(&mut out, self.refresh_token.as_str());
        out.push_str(",\"access_token\":");
        json_string(&mut out, self.access_token.as_str());
        out.push_str(&format!(",\"expires_at_unix\":{},\"refresh_margin_secs\":{},\"scope\":", self.expires_at_unix, self.refresh_margin_secs));
        json_string(&mut out, &self.scope);
        out.push('}');
        SecretString::new(out)
    }
    pub fn from_json(bytes: &[u8]) -> Result<Self, CredentialError> {
        let value = parse(bytes).map_err(|error| CredentialError::InvalidData(error.to_string()))?;
        let text = |key: &str| value.get(key).and_then(Value::as_str).unwrap_or("").to_owned();
        let refresh_token = SecretString::new(text("refresh_token"));
        if refresh_token.is_empty() {
            return Err(CredentialError::InvalidData("no refresh token".into()));
        }
        Ok(Self {
            access_token: SecretString::new(text("access_token")),
            refresh_token,
            expires_at_unix: value.get("expires_at_unix").and_then(Value::as_i64).unwrap_or(0),
            refresh_margin_secs: value.get("refresh_margin_secs").and_then(Value::as_i64)
                .unwrap_or(PROACTIVE_REFRESH_MARGIN_SECS).clamp(0, PROACTIVE_REFRESH_MARGIN_SECS),
            scope: text("scope"),
        })
    }
}

/// The saved tokens of `email`, if any.
pub fn load_tokens(store: &dyn CredentialStore, email: &str) -> Result<Option<OAuthTokens>, CredentialError> {
    match store.get(&token_store_key(email))? {
        Some(secret) => OAuthTokens::from_json(secret.as_bytes()).map(Some),
        None => Ok(None),
    }
}

pub fn save_tokens(store: &dyn CredentialStore, email: &str, tokens: &OAuthTokens) -> Result<(), CredentialError> {
    store.set(&token_store_key(email), tokens.to_secret_json().as_str().as_bytes())
}

pub struct PkceChallenge {
    pub verifier: SecretString,
    pub challenge: String,
    pub state: SecretString,
}

impl PkceChallenge {
    pub fn generate() -> Result<Self, OAuthError> {
        let (mut verifier, mut state) = ([0u8; 32], [0u8; 32]);
        makepad_network::os_random(&mut verifier).map_err(|_| OAuthError::Random)?;
        makepad_network::os_random(&mut state).map_err(|_| OAuthError::Random)?;
        Ok(Self::from_entropy(verifier, state))
    }
    pub fn from_entropy(verifier_bytes: [u8; 32], state_bytes: [u8; 32]) -> Self {
        let verifier = base64url_encode_nopad(&verifier_bytes);
        let challenge = base64url_encode_nopad(&makepad_network::digest::sha256_hash(verifier.as_bytes()));
        Self {
            verifier: SecretString::new(verifier),
            challenge,
            state: SecretString::new(base64url_encode_nopad(&state_bytes)),
        }
    }
}

const SUCCESS_PAGE: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>Makepad Mail</title></head><body style=\"font-family:system-ui,sans-serif;margin:3em\"><h2>You are signed in</h2><p>Makepad Mail is connected to Gmail. You can close this tab.</p></body></html>";
const DENIED_PAGE: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>Makepad Mail</title></head><body style=\"font-family:system-ui,sans-serif;margin:3em\"><h2>Sign-in was not completed</h2><p>Makepad Mail was not connected. You can close this tab and try again from the app.</p></body></html>";
const REFUSED_PAGE: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>Makepad Mail</title></head><body style=\"font-family:system-ui,sans-serif;margin:3em\"><h2>This request was not accepted</h2><p>Return to Makepad Mail and start the sign-in again.</p></body></html>";
const NOT_FOUND_PAGE: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>Makepad Mail</title></head><body>Not found</body></html>";

/// Answer with a fixed page. Nothing from the request is ever echoed.
fn respond(stream: &mut TcpStream, status: &str, page: &str) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n",
        page.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(page.as_bytes());
    let _ = stream.flush();
    let _ = stream.shutdown(std::net::Shutdown::Write);
}

/// What one connection to the listener meant for the sign-in.
enum Callback {
    /// Not the answer (a favicon probe, a stray request): keep listening.
    KeepWaiting,
    Done(Result<String, OAuthError>),
}

/// The query's pairs, decoded. `None` for malformed encoding or a repeated key.
fn query_pairs(query: &str) -> Option<Vec<(String, String)>> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    for piece in query.split('&').filter(|piece| !piece.is_empty()) {
        let (key, value) = piece.split_once('=').unwrap_or((piece, ""));
        let key = percent_decode_query(key).ok()?;
        if pairs.iter().any(|(seen, _)| *seen == key) {
            return None;
        }
        pairs.push((key, percent_decode_query(value).ok()?));
    }
    Some(pairs)
}

fn read_head(stream: &mut TcpStream) -> Option<String> {
    let deadline = Instant::now() + SOCKET_DEADLINE;
    let mut head = Vec::new();
    let mut chunk = [0u8; 2048];
    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() || head.len() > MAX_CALLBACK_HEAD {
            return None;
        }
        stream.set_read_timeout(Some(left)).ok()?;
        match stream.read(&mut chunk) {
            Ok(n) if n > 0 => head.extend_from_slice(&chunk[..n]),
            _ => return None,
        }
    }
    if head.len() > MAX_CALLBACK_HEAD {
        return None;
    }
    String::from_utf8(head).ok()
}

fn handle_callback(mut stream: TcpStream, expected_state: &SecretString) -> Callback {
    // Fail closed: only this computer may answer, and only promptly.
    if !stream.peer_addr().is_ok_and(|peer| peer.ip().is_loopback()) {
        return Callback::KeepWaiting;
    }
    if stream.set_nonblocking(false).is_err() || stream.set_write_timeout(Some(SOCKET_DEADLINE)).is_err() {
        return Callback::KeepWaiting;
    }
    let Some(head) = read_head(&mut stream) else {
        respond(&mut stream, "400 Bad Request", REFUSED_PAGE);
        return Callback::KeepWaiting;
    };
    let mut request_line = head.lines().next().unwrap_or("").split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (request_line.next(), request_line.next(), request_line.next(), request_line.next())
    else {
        respond(&mut stream, "400 Bad Request", REFUSED_PAGE);
        return Callback::KeepWaiting;
    };
    if !version.starts_with("HTTP/1.") {
        respond(&mut stream, "400 Bad Request", REFUSED_PAGE);
        return Callback::KeepWaiting;
    }
    if method != "GET" {
        respond(&mut stream, "405 Method Not Allowed", REFUSED_PAGE);
        return Callback::KeepWaiting;
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != "/callback" {
        // Browsers ask for /favicon.ico on their own.
        respond(&mut stream, "404 Not Found", NOT_FOUND_PAGE);
        return Callback::KeepWaiting;
    }
    let Some(pairs) = query_pairs(query) else {
        respond(&mut stream, "400 Bad Request", REFUSED_PAGE);
        return Callback::Done(Err(OAuthError::InvalidCallback("malformed callback query".into())));
    };
    let field = |name: &str| pairs.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str());
    if !constant_time_eq(field("state").unwrap_or("").as_bytes(), expected_state.as_str().as_bytes()) {
        respond(&mut stream, "400 Bad Request", REFUSED_PAGE);
        return Callback::Done(Err(OAuthError::StateMismatch));
    }
    if let Some(error) = field("error") {
        respond(&mut stream, "200 OK", DENIED_PAGE);
        if error == "access_denied" {
            return Callback::Done(Err(OAuthError::UserDenied));
        }
        let code: String = error.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '_').take(64).collect();
        return Callback::Done(Err(OAuthError::ProviderError(code)));
    }
    match field("code").filter(|code| !code.is_empty()) {
        Some(code) => {
            respond(&mut stream, "200 OK", SUCCESS_PAGE);
            Callback::Done(Ok(code.to_owned()))
        }
        None => {
            respond(&mut stream, "400 Bad Request", REFUSED_PAGE);
            Callback::Done(Err(OAuthError::InvalidCallback("no authorization code".into())))
        }
    }
}

/// A sign-in that has its listener open and its browser URL ready.
pub struct PendingAuthFlow {
    pub authorize_url: String,
    pub redirect_uri: String,
    pub pkce: PkceChallenge,
    listener: TcpListener,
}

impl PendingAuthFlow {
    pub fn start(config: &OAuthClientConfig, login_hint: Option<&str>) -> Result<Self, OAuthError> {
        Self::start_with(config, login_hint, PkceChallenge::generate()?)
    }
    fn start_with(config: &OAuthClientConfig, login_hint: Option<&str>, pkce: PkceChallenge) -> Result<Self, OAuthError> {
        // 127.0.0.1 only, on a port the system picks: never a wildcard address.
        let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|e| OAuthError::Listen(e.to_string()))?;
        listener.set_nonblocking(true).map_err(|e| OAuthError::Listen(e.to_string()))?;
        let port = listener.local_addr().map_err(|e| OAuthError::Listen(e.to_string()))?.port();
        let redirect_uri = format!("http://127.0.0.1:{port}/callback");
        let mut pairs = vec![
            ("client_id", config.client_id.as_str()),
            ("redirect_uri", redirect_uri.as_str()),
            ("response_type", "code"),
            ("scope", GMAIL_SCOPES),
            ("code_challenge", pkce.challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("state", pkce.state.as_str()),
            ("access_type", "offline"),
            ("prompt", "consent"),
        ];
        if let Some(hint) = login_hint.filter(|hint| !hint.is_empty()) {
            pairs.push(("login_hint", hint));
        }
        let authorize_url = format!("{}?{}", config.endpoints.auth_url, form_encode(&pairs));
        Ok(Self { authorize_url, redirect_uri, pkce, listener })
    }
    /// Wait for the browser's redirect and return the authorization code.
    /// The listener answers one sign-in and closes when this returns.
    pub fn wait_for_callback(self, cancel: &CancelToken, timeout: Duration) -> Result<String, OAuthError> {
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.is_cancelled() {
                return Err(OAuthError::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(OAuthError::TimedOut);
            }
            match self.listener.accept() {
                Ok((stream, _)) => {
                    if let Callback::Done(result) = handle_callback(stream, &self.pkce.state) {
                        return result;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(25)),
            }
        }
    }
}

fn post_form(url: &str, pairs: &[(&str, &str)], cancel: &CancelToken, timeout: Duration) -> Result<Response, OAuthError> {
    // The body may carry a code, a token or the client secret.
    let body = SecretString::new(form_encode(pairs));
    let limits = Limits { connect_timeout: timeout, idle_timeout: timeout, ..Limits::default() };
    let request = Request::post(url)
        .user_agent(MAIL_USER_AGENT)
        .and_then(|request| request.header("Content-Type", "application/x-www-form-urlencoded"))
        .and_then(|request| request.header("Accept", "application/json"))
        .map_err(|error| OAuthError::Network(error.to_string()))?
        .body(body.as_str().as_bytes().to_vec())
        .limits(limits)
        .cancel_token(cancel.clone());
    match request_no_redirect(request) {
        Ok(response) => Ok(response),
        Err(HttpError::Cancelled) => Err(OAuthError::Cancelled),
        Err(error) => Err(OAuthError::Network(error.to_string())),
    }
}

/// What the token endpoint granted.
struct Grant {
    access_token: SecretString,
    refresh_token: Option<SecretString>,
    expires_at_unix: i64,
    refresh_margin_secs: i64,
    scope: Option<String>,
}

fn read_grant(response: &Response, now_unix: i64) -> Result<Grant, OAuthError> {
    let value = parse(&response.body);
    if response.status != 200 {
        let error: String = value
            .as_ref()
            .ok()
            .and_then(|value| value.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
            .take(64)
            .collect();
        return Err(match error.as_str() {
            "invalid_grant" | "invalid_client" | "unauthorized_client" => OAuthError::InvalidGrant(error),
            _ => OAuthError::Rejected { status: response.status, error },
        });
    }
    let value = value.map_err(|error| OAuthError::InvalidResponse(error.to_string()))?;
    let text = |key: &str| value.get(key).and_then(Value::as_str).filter(|text| !text.is_empty());
    if !text("token_type").is_some_and(|kind| kind.eq_ignore_ascii_case("Bearer")) {
        return Err(OAuthError::InvalidResponse("the token is not a bearer token".into()));
    }
    let access_token = text("access_token").ok_or_else(|| OAuthError::InvalidResponse("no access token".into()))?;
    let lifetime = match value.get("expires_in") {
        None => 3600,
        Some(value) => value.as_i64().filter(|secs| *secs > 0)
            .ok_or_else(|| OAuthError::InvalidResponse("invalid access token lifetime".into()))?,
    };
    Ok(Grant {
        access_token: SecretString::new(access_token.to_owned()),
        refresh_token: text("refresh_token").map(|token| SecretString::new(token.to_owned())),
        expires_at_unix: now_unix.saturating_add(lifetime),
        refresh_margin_secs: PROACTIVE_REFRESH_MARGIN_SECS.min(lifetime / 2),
        scope: text("scope").map(str::to_owned),
    })
}

/// Trade the authorization code for tokens (RFC 6749 §4.1.3 with PKCE).
pub fn exchange_authorization_code(
    config: &OAuthClientConfig,
    code: &str,
    redirect_uri: &str,
    verifier: &SecretString,
    now_unix: i64,
    cancel: &CancelToken,
) -> Result<OAuthTokens, OAuthError> {
    let mut pairs = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("client_id", config.client_id.as_str()),
        ("redirect_uri", redirect_uri),
        ("code_verifier", verifier.as_str()),
    ];
    // Google's desktop clients need their secret here even with PKCE.
    if let Some(secret) = config.client_secret.as_ref().filter(|secret| !secret.is_empty()) {
        pairs.push(("client_secret", secret.as_str()));
    }
    let response = post_form(&config.endpoints.token_url, &pairs, cancel, TOKEN_TIMEOUT)?;
    let grant = read_grant(&response, now_unix)?;
    let scope = grant.scope.unwrap_or_default();
    // Google lets a person untick single permissions on the consent page.
    if !scope.split_ascii_whitespace().any(|granted| granted == REQUIRED_GMAIL_SCOPE) {
        return Err(OAuthError::MissingRequiredScope);
    }
    Ok(OAuthTokens {
        access_token: grant.access_token,
        refresh_token: grant.refresh_token.ok_or(OAuthError::MissingRefreshToken)?,
        expires_at_unix: grant.expires_at_unix,
        refresh_margin_secs: grant.refresh_margin_secs,
        scope,
    })
}

/// A fresh access token. The result's refresh token is the new one when
/// Google rotated it and `refresh_token` otherwise; its scope is empty when
/// Google did not repeat it.
pub fn refresh_access_token(
    config: &OAuthClientConfig,
    refresh_token: &SecretString,
    now_unix: i64,
    cancel: &CancelToken,
) -> Result<OAuthTokens, OAuthError> {
    let mut pairs = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token.as_str()),
        ("client_id", config.client_id.as_str()),
    ];
    if let Some(secret) = config.client_secret.as_ref().filter(|secret| !secret.is_empty()) {
        pairs.push(("client_secret", secret.as_str()));
    }
    let response = post_form(&config.endpoints.token_url, &pairs, cancel, TOKEN_TIMEOUT)?;
    let grant = read_grant(&response, now_unix)?;
    Ok(OAuthTokens {
        access_token: grant.access_token,
        refresh_token: grant.refresh_token.unwrap_or_else(|| refresh_token.clone()),
        expires_at_unix: grant.expires_at_unix,
        refresh_margin_secs: grant.refresh_margin_secs,
        scope: grant.scope.unwrap_or_default(),
    })
}

/// Tell Google to forget a token (and the grant behind a refresh token).
pub fn revoke_token(endpoints: &OAuthEndpoints, token: &SecretString, cancel: &CancelToken) -> Result<(), OAuthError> {
    let response = post_form(&endpoints.revoke_url, &[("token", token.as_str())], cancel, REVOKE_TIMEOUT)?;
    if response.status == 200 {
        Ok(())
    } else {
        Err(OAuthError::Rejected { status: response.status, error: String::new() })
    }
}

pub fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
}

struct TokenState {
    tokens: OAuthTokens,
    refreshing: bool,
    reauth_required: Option<String>,
    transient_failure: Option<(Instant, String)>,
}

/// The tokens of one account, shared by every request. At most one refresh
/// is in flight; once Google refuses the grant nothing is sent until the
/// person signs in again.
pub struct TokenManager {
    email: String,
    config: OAuthClientConfig,
    store: Arc<dyn CredentialStore>,
    state: Mutex<TokenState>,
    changed: Condvar,
    clock: Box<dyn Fn() -> i64 + Send + Sync>,
}

/// Ends a refresh however it ends, a panic included, and wakes the waiters.
struct RefreshGuard<'a>(&'a TokenManager);
impl Drop for RefreshGuard<'_> {
    fn drop(&mut self) {
        self.0.lock().refreshing = false;
        self.0.changed.notify_all();
    }
}

impl TokenManager {
    pub fn new(email: String, config: OAuthClientConfig, store: Arc<dyn CredentialStore>, initial: OAuthTokens) -> Self {
        Self::with_clock(email, config, store, initial, Box::new(unix_now))
    }
    pub fn with_clock(
        email: String,
        config: OAuthClientConfig,
        store: Arc<dyn CredentialStore>,
        initial: OAuthTokens,
        clock: Box<dyn Fn() -> i64 + Send + Sync>,
    ) -> Self {
        Self {
            email,
            config,
            store,
            state: Mutex::new(TokenState { tokens: initial, refreshing: false, reauth_required: None, transient_failure: None }),
            changed: Condvar::new(),
            clock,
        }
    }
    fn lock(&self) -> MutexGuard<'_, TokenState> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
    pub fn email(&self) -> &str {
        &self.email
    }
    pub fn endpoints(&self) -> &OAuthEndpoints {
        &self.config.endpoints
    }
    pub fn is_reauth_required(&self) -> bool {
        self.lock().reauth_required.is_some()
    }
    pub fn reauth_reason(&self) -> Option<String> {
        self.lock().reauth_required.clone()
    }
    pub fn current_refresh_token(&self) -> Option<SecretString> {
        Some(self.lock().tokens.refresh_token.clone()).filter(|token| !token.is_empty())
    }
    /// Stop every request of this account until a new sign-in.
    pub fn require_reauth(&self, reason: &str) {
        {
            let mut state = self.lock();
            state.reauth_required.get_or_insert_with(|| reason.to_owned());
            state.tokens.access_token = SecretString::new(String::new());
        }
        self.changed.notify_all();
    }

    /// Refresh within five minutes of expiry, or halfway through a shorter
    /// grant. Callers arriving during a refresh share its result.
    pub fn valid_access_token(&self, cancel: &CancelToken) -> Result<SecretString, GmailError> {
        let (refresh_token, scope) = {
            let mut state = self.lock();
            loop {
                if let Some(reason) = &state.reauth_required {
                    return Err(GmailError::AuthRequired(reason.clone()));
                }
                if cancel.is_cancelled() {
                    return Err(GmailError::Cancelled);
                }
                if !state.refreshing {
                    let fresh = (self.clock)().saturating_add(state.tokens.refresh_margin_secs) < state.tokens.expires_at_unix;
                    if fresh && !state.tokens.access_token.is_empty() {
                        return Ok(state.tokens.access_token.clone());
                    }
                    if let Some((at, reason)) = &state.transient_failure {
                        if at.elapsed() < Duration::from_secs(1) {
                            return Err(GmailError::Unavailable(reason.clone()));
                        }
                    }
                    state.transient_failure = None;
                    state.refreshing = true;
                    break (state.tokens.refresh_token.clone(), state.tokens.scope.clone());
                }
                state = self
                    .changed
                    .wait_timeout(state, Duration::from_millis(100))
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .0;
            }
        };
        // The network call runs without the lock; the guard clears
        // `refreshing` and wakes the waiters on every way out.
        let _refresh = RefreshGuard(self);
        match refresh_access_token(&self.config, &refresh_token, (self.clock)(), cancel) {
            Ok(mut tokens) => {
                if tokens.scope.is_empty() {
                    tokens.scope = scope;
                }
                // Saved before anyone is woken: a rotated refresh token must not be lost.
                if save_tokens(&*self.store, &self.email, &tokens).is_err() {
                    makepad_widgets::log!("mail: the refreshed Gmail tokens could not be saved");
                }
                let access_token = tokens.access_token.clone();
                self.lock().tokens = tokens;
                Ok(access_token)
            }
            Err(OAuthError::Cancelled) => Err(GmailError::Cancelled),
            Err(error @ OAuthError::InvalidGrant(_)) => Err(self.latch(&error)),
            // Any other refusal of the request itself will be refused again.
            Err(error @ OAuthError::Rejected { status, .. }) if (400..500).contains(&status) && status != 408 && status != 429 => {
                Err(self.latch(&error))
            }
            Err(error) => {
                let reason = error.to_string();
                self.lock().transient_failure = Some((Instant::now(), reason.clone()));
                Err(GmailError::Unavailable(reason))
            }
        }
    }
    fn latch(&self, error: &OAuthError) -> GmailError {
        let reason = error.to_string();
        let mut state = self.lock();
        state.reauth_required = Some(reason.clone());
        state.tokens.access_token = SecretString::new(String::new());
        GmailError::AuthRequired(reason)
    }

    /// After a 401 for `failed_token`: the token another caller already
    /// refreshed to, or one refresh now.
    pub fn refresh_after_401(&self, failed_token: &str, cancel: &CancelToken) -> Result<SecretString, GmailError> {
        {
            let mut state = self.lock();
            if constant_time_eq(state.tokens.access_token.as_str().as_bytes(), failed_token.as_bytes()) {
                state.tokens.expires_at_unix = 0;
            }
        }
        self.valid_access_token(cancel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::MemoryCredentialStore;
    use crate::gmail::testutil::{MockResponse, MockServer};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn config(server: Option<&MockServer>, secret: Option<&str>) -> OAuthClientConfig {
        let endpoints = match server {
            Some(server) => OAuthEndpoints {
                auth_url: format!("{}/auth", server.url),
                token_url: format!("{}/token", server.url),
                revoke_url: format!("{}/revoke", server.url),
            },
            None => OAuthEndpoints::default(),
        };
        OAuthClientConfig {
            client_id: "client-1.apps.googleusercontent.com".into(),
            client_secret: secret.map(|secret| SecretString::new(secret.into())),
            endpoints,
        }
    }

    fn tokens(access: &str, refresh: &str, expires_at_unix: i64) -> OAuthTokens {
        OAuthTokens {
            access_token: SecretString::new(access.into()),
            refresh_token: SecretString::new(refresh.into()),
            expires_at_unix,
            refresh_margin_secs: PROACTIVE_REFRESH_MARGIN_SECS,
            scope: GMAIL_SCOPES.into(),
        }
    }

    /// Send one raw request to the flow's listener; the status line and the whole answer.
    fn browser(redirect_uri: &str, request: &str) -> (String, String) {
        let address = redirect_uri.trim_start_matches("http://").trim_end_matches("/callback");
        let mut stream = TcpStream::connect(address).unwrap();
        stream.write_all(request.as_bytes()).unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        (answer.lines().next().unwrap_or("").to_owned(), answer)
    }

    fn waiting(flow: PendingAuthFlow, cancel: &CancelToken, timeout: Duration) -> std::thread::JoinHandle<Result<String, OAuthError>> {
        let cancel = cancel.clone();
        std::thread::spawn(move || flow.wait_for_callback(&cancel, timeout))
    }

    #[test]
    fn pkce_matches_rfc7636_appendix_b() {
        let verifier_bytes = [
            116, 24, 223, 180, 151, 153, 224, 37, 79, 250, 96, 125, 216, 173, 187, 186, 22, 212, 37, 77, 105, 214,
            191, 240, 91, 88, 5, 88, 83, 132, 141, 121,
        ];
        let pkce = PkceChallenge::from_entropy(verifier_bytes, [7; 32]);
        assert_eq!(pkce.verifier.as_str(), "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk");
        assert_eq!(pkce.challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        assert_eq!(pkce.state.as_str().len(), 43, "32 bytes of state, unpadded");
        let (first, second) = (PkceChallenge::generate().unwrap(), PkceChallenge::generate().unwrap());
        assert_ne!(first.verifier, second.verifier, "each sign-in has its own verifier");
        assert_ne!(first.state, second.state, "and its own state");
    }

    #[test]
    fn authorize_url_has_required_google_desktop_params() {
        let flow = PendingAuthFlow::start(&config(None, Some("shh-secret")), Some("user@gmail.com")).unwrap();
        let url = &flow.authorize_url;
        let port = flow.redirect_uri.trim_start_matches("http://127.0.0.1:").trim_end_matches("/callback");
        assert!(port.parse::<u16>().is_ok_and(|port| port != 0), "{}", flow.redirect_uri);
        assert!(url.starts_with("https://accounts.google.com/o/oauth2/v2/auth?client_id=client-1.apps.googleusercontent.com&"));
        for part in [
            "response_type=code".to_owned(),
            "code_challenge_method=S256".to_owned(),
            "access_type=offline".to_owned(),
            "prompt=consent".to_owned(),
            format!("redirect_uri=http%3A%2F%2F127.0.0.1%3A{port}%2Fcallback"),
            "scope=https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fgmail.modify%20https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fuserinfo.email".to_owned(),
            format!("code_challenge={}", flow.pkce.challenge),
            format!("state={}", flow.pkce.state.as_str()),
            "login_hint=user%40gmail.com".to_owned(),
        ] {
            assert!(url.split(['?', '&']).any(|pair| pair == part), "{part} missing from {url}");
        }
        assert!(!url.contains("client_secret") && !url.contains("shh-secret"), "the secret never enters the URL");
        assert!(!url.contains(flow.pkce.verifier.as_str()), "nor does the verifier");
        let shown = format!("{:?}", config(None, Some("shh-secret")));
        assert!(!shown.contains("shh-secret"), "{shown}");
    }

    #[test]
    fn loopback_server_ignores_favicon_decodes_code_and_checks_state() {
        let cancel = CancelToken::new();
        let flow = PendingAuthFlow::start(&config(None, None), None).unwrap();
        let (uri, state) = (flow.redirect_uri.clone(), flow.pkce.state.as_str().to_owned());
        let wait = waiting(flow, &cancel, Duration::from_secs(20));
        assert!(browser(&uri, "GET /favicon.ico HTTP/1.1\r\nHost: x\r\n\r\n").0.contains("404"));
        assert!(browser(&uri, "POST /callback HTTP/1.1\r\nHost: x\r\n\r\n").0.contains("405"));
        assert!(browser(&uri, "GET /other HTTP/1.1\r\nHost: x\r\n\r\n").0.contains("404"));
        let (status, answer) = browser(
            &uri,
            &format!("GET /callback?state={state}&code=4%2F0Abc%2B123&scope=https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fgmail.modify HTTP/1.1\r\nHost: x\r\n\r\n"),
        );
        assert!(status.contains("200"), "{status}");
        for header in ["Cache-Control: no-store", "Referrer-Policy: no-referrer", "X-Content-Type-Options: nosniff"] {
            assert!(answer.contains(header), "{header} missing");
        }
        assert!(!answer.contains("0Abc"), "the page never repeats the code");
        assert_eq!(wait.join().unwrap(), Ok("4/0Abc+123".to_owned()), "the code arrives decoded");
        assert!(TcpStream::connect(uri.trim_start_matches("http://").trim_end_matches("/callback")).is_err(), "single use: the listener is closed");

        for query in ["code=a&code=b", "code=%ZZ"] {
            let flow = PendingAuthFlow::start(&config(None, None), None).unwrap();
            let (uri, state) = (flow.redirect_uri.clone(), flow.pkce.state.as_str().to_owned());
            let wait = waiting(flow, &cancel, Duration::from_secs(20));
            let (status, _) = browser(&uri, &format!("GET /callback?state={state}&{query} HTTP/1.1\r\nHost: x\r\n\r\n"));
            assert!(status.contains("400"));
            assert_eq!(wait.join().unwrap(), Err(OAuthError::InvalidCallback("malformed callback query".into())));
        }

        // A wrong state ends the sign-in.
        let flow = PendingAuthFlow::start(&config(None, None), None).unwrap();
        let uri = flow.redirect_uri.clone();
        let wait = waiting(flow, &cancel, Duration::from_secs(20));
        let (status, answer) = browser(&uri, "GET /callback?state=wrong&code=<b>4abc</b> HTTP/1.1\r\nHost: x\r\n\r\n");
        assert!(status.contains("400"), "{status}");
        assert!(!answer.contains("4abc"), "nothing from the request is echoed");
        assert_eq!(wait.join().unwrap(), Err(OAuthError::StateMismatch));

        // Cancel on Google's page.
        let flow = PendingAuthFlow::start(&config(None, None), None).unwrap();
        let (uri, state) = (flow.redirect_uri.clone(), flow.pkce.state.as_str().to_owned());
        let wait = waiting(flow, &cancel, Duration::from_secs(20));
        let (status, _) = browser(&uri, &format!("GET /callback?error=access_denied&state={state} HTTP/1.1\r\nHost: x\r\n\r\n"));
        assert!(status.contains("200"), "{status}");
        assert_eq!(wait.join().unwrap(), Err(OAuthError::UserDenied));

        // Cancel in the app, and the overall timeout.
        let flow = PendingAuthFlow::start(&config(None, None), None).unwrap();
        let wait = waiting(flow, &cancel, Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(40));
        // Twenty seconds are left on the wait: only the cancel ends it.
        cancel.cancel();
        assert_eq!(wait.join().unwrap(), Err(OAuthError::Cancelled));
        let flow = PendingAuthFlow::start(&config(None, None), None).unwrap();
        assert_eq!(flow.wait_for_callback(&CancelToken::new(), Duration::from_millis(60)), Err(OAuthError::TimedOut));
    }

    #[test]
    fn token_exchange_includes_optional_secret_and_rejects_missing_scope() {
        let server = MockServer::start(|request| {
            let scope = "https://www.googleapis.com/auth/userinfo.email https://www.googleapis.com/auth/gmail.modify";
            match request.field("code").as_deref() {
                Some("ok") => MockResponse::json(200, &format!(r#"{{"access_token":"at-1","expires_in":3599,"refresh_token":"rt-1","scope":"{scope}","token_type":"bearer"}}"#)),
                Some("noscope") => MockResponse::json(200, r#"{"access_token":"at-1","expires_in":3599,"refresh_token":"rt-1","scope":"https://www.googleapis.com/auth/userinfo.email","token_type":"Bearer"}"#),
                Some("norefresh") => MockResponse::json(200, &format!(r#"{{"access_token":"at-1","expires_in":3599,"scope":"{scope}","token_type":"Bearer"}}"#)),
                Some("mac") => MockResponse::json(200, &format!(r#"{{"access_token":"at-1","expires_in":3599,"refresh_token":"rt-1","scope":"{scope}","token_type":"mac"}}"#)),
                _ => MockResponse::json(400, r#"{"error":"invalid_grant","error_description":"Bad Request"}"#),
            }
        });
        let cancel = CancelToken::new();
        let verifier = SecretString::new("verifier-123".into());
        let exchange = |config: &OAuthClientConfig, code: &str| {
            exchange_authorization_code(config, code, "http://127.0.0.1:5/callback", &verifier, 1000, &cancel)
        };
        let granted = exchange(&config(Some(&server), Some("shh-secret")), "ok").unwrap();
        assert_eq!(granted.access_token.as_str(), "at-1");
        assert_eq!(granted.refresh_token.as_str(), "rt-1");
        assert_eq!(granted.expires_at_unix, 4599);
        let sent = server.requests().pop().unwrap();
        assert_eq!((sent.method.as_str(), sent.path()), ("POST", "/token"));
        assert_eq!(sent.header("content-type"), Some("application/x-www-form-urlencoded"));
        assert_eq!(sent.header("user-agent"), Some("MakepadMail/0.1"));
        for (key, value) in [
            ("grant_type", "authorization_code"),
            ("code", "ok"),
            ("client_id", "client-1.apps.googleusercontent.com"),
            ("redirect_uri", "http://127.0.0.1:5/callback"),
            ("code_verifier", "verifier-123"),
            ("client_secret", "shh-secret"),
        ] {
            assert_eq!(sent.field(key).as_deref(), Some(value), "{key}");
        }
        exchange(&config(Some(&server), None), "ok").unwrap();
        assert_eq!(server.requests().pop().unwrap().field("client_secret"), None, "no secret configured, none sent");
        let public = config(Some(&server), None);
        assert_eq!(exchange(&public, "noscope").err(), Some(OAuthError::MissingRequiredScope));
        assert_eq!(exchange(&public, "norefresh").err(), Some(OAuthError::MissingRefreshToken));
        assert!(matches!(exchange(&public, "mac"), Err(OAuthError::InvalidResponse(_))));
        assert_eq!(exchange(&public, "used").err(), Some(OAuthError::InvalidGrant("invalid_grant".into())));
        let shown = format!("{granted:?}");
        assert!(!shown.contains("at-1") && !shown.contains("rt-1"), "{shown}");
    }

    #[test]
    fn token_manager_single_flight_refresh_and_rotation() {
        let posts = Arc::new(AtomicUsize::new(0));
        let counted = posts.clone();
        let server = MockServer::start(move |request| {
            counted.fetch_add(1, Ordering::SeqCst);
            assert_eq!(request.field("grant_type").as_deref(), Some("refresh_token"));
            assert_eq!(request.field("refresh_token").as_deref(), Some("rt-old"));
            // Long enough for every caller to arrive during the refresh.
            std::thread::sleep(Duration::from_millis(80));
            MockResponse::json(200, r#"{"access_token":"at-new","expires_in":3600,"refresh_token":"rt-rotated","token_type":"Bearer"}"#)
        });
        let store = Arc::new(MemoryCredentialStore::new());
        let manager = Arc::new(TokenManager::with_clock(
            "user@gmail.com".into(),
            config(Some(&server), None),
            store.clone(),
            tokens("at-old", "rt-old", 10_000 + 100),
            Box::new(|| 10_000),
        ));
        let callers: Vec<_> = (0..8)
            .map(|_| {
                let manager = manager.clone();
                std::thread::spawn(move || manager.valid_access_token(&CancelToken::new()))
            })
            .collect();
        for caller in callers {
            assert_eq!(caller.join().unwrap().unwrap().as_str(), "at-new", "every caller gets the new token");
        }
        assert_eq!(posts.load(Ordering::SeqCst), 1, "exactly one refresh for eight callers");
        let saved = load_tokens(&*store, "user@gmail.com").unwrap().unwrap();
        assert_eq!(saved.refresh_token.as_str(), "rt-rotated", "the rotated refresh token is stored");
        assert_eq!(saved.access_token.as_str(), "at-new");
        assert_eq!(saved.expires_at_unix, 13_600);
        assert_eq!(saved.scope, GMAIL_SCOPES, "the scope is kept when Google does not repeat it");
        assert_eq!(manager.current_refresh_token().unwrap().as_str(), "rt-rotated");
        // A 401 for the old token is answered with the token already rotated to.
        assert_eq!(manager.refresh_after_401("at-old", &CancelToken::new()).unwrap().as_str(), "at-new");
        assert_eq!(posts.load(Ordering::SeqCst), 1, "no second refresh for a stale 401");
        let cancelled = CancelToken::new();
        cancelled.cancel();
        assert_eq!(manager.refresh_after_401("at-new", &cancelled), Err(GmailError::Cancelled));
    }

    #[test]
    fn short_grants_and_transient_failures_are_shared() {
        let now = Arc::new(std::sync::atomic::AtomicI64::new(1000));
        let clock = now.clone();
        let server = MockServer::start(|_| MockResponse::json(200, r#"{"access_token":"short","expires_in":30,"token_type":"Bearer"}"#));
        let store = Arc::new(MemoryCredentialStore::new());
        let manager = TokenManager::with_clock("a".into(), config(Some(&server), None), store.clone(), tokens("old", "rt", 0),
            Box::new(move || clock.load(Ordering::Relaxed)));
        let cancel = CancelToken::new();
        assert_eq!(manager.valid_access_token(&cancel).unwrap().as_str(), "short");
        now.store(1014, Ordering::Relaxed);
        assert_eq!(manager.valid_access_token(&cancel).unwrap().as_str(), "short");
        assert_eq!(server.count("POST", "/token"), 1);
        assert_eq!(load_tokens(&*store, "a").unwrap().unwrap().refresh_margin_secs, 15);
        now.store(1015, Ordering::Relaxed);
        manager.valid_access_token(&cancel).unwrap();
        assert_eq!(server.count("POST", "/token"), 2);
        let offline = MockServer::start(|_| MockResponse::json(503, "{}"));
        let manager = TokenManager::with_clock("a".into(), config(Some(&offline), None), store, tokens("old", "rt", 0), Box::new(|| 1000));
        for _ in 0..4 {
            assert!(matches!(manager.valid_access_token(&cancel), Err(GmailError::Unavailable(_))));
        }
        assert_eq!(offline.count("POST", "/token"), 1);
    }

    #[test]
    fn token_manager_invalid_grant_latches_circuit_breaker() {
        let server = MockServer::start(|_| MockResponse::json(400, r#"{"error":"invalid_grant","error_description":"Token has been expired or revoked."}"#));
        let manager = TokenManager::with_clock(
            "user@gmail.com".into(),
            config(Some(&server), None),
            Arc::new(MemoryCredentialStore::new()),
            tokens("at-old", "rt-old", 0),
            Box::new(|| 10_000),
        );
        let cancel = CancelToken::new();
        assert!(!manager.is_reauth_required());
        assert!(matches!(manager.valid_access_token(&cancel), Err(GmailError::AuthRequired(_))));
        assert_eq!(server.count("POST", "/token"), 1);
        for _ in 0..5 {
            assert!(matches!(manager.valid_access_token(&cancel), Err(GmailError::AuthRequired(_))));
        }
        assert!(matches!(manager.refresh_after_401("at-old", &cancel), Err(GmailError::AuthRequired(_))));
        assert_eq!(server.count("POST", "/token"), 1, "no request after the breaker latched");
        assert!(manager.is_reauth_required());
    }

    #[test]
    fn revoke_posts_token_form_encoded() {
        let server = MockServer::start(|request| {
            MockResponse::json(if request.field("token").as_deref() == Some("rt/1+x") { 200 } else { 400 }, "{}")
        });
        let endpoints = config(Some(&server), None).endpoints;
        revoke_token(&endpoints, &SecretString::new("rt/1+x".into()), &CancelToken::new()).unwrap();
        let sent = server.requests().pop().unwrap();
        assert_eq!((sent.method.as_str(), sent.path()), ("POST", "/revoke"));
        assert_eq!(sent.body_text(), "token=rt%2F1%2Bx", "form-encoded");
        assert_eq!(sent.header("content-type"), Some("application/x-www-form-urlencoded"));
        assert_eq!(sent.header("user-agent"), Some("MakepadMail/0.1"));
        assert!(revoke_token(&endpoints, &SecretString::new("other".into()), &CancelToken::new()).is_err());
    }
}
