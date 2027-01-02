#![forbid(unsafe_code)]
//! The window checks the caller and snapshots all inputs. Only owned, validated
//! data crosses to the authenticator, on the frame-bound crypto worker queue.
use crate::fetch_js::Capability;
use crate::js_host::{accessor, arg, field, internal, method, own, prop, host_parts, with_host, WebHost};
use crate::messaging_js::{define_interface, illegal};
use crate::navigator_js::{navigator_doc, CREDENTIALS};
use crate::web_apis::for_each_iterable;
use crate::ProfileId;
use makepad_base64::{base64_encode, BASE64_URL_SAFE};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsException, JsValue, ObjId};
use makepad_web_dom::NodeId;
use makepad_web_net::{registrable_domain, Host, Origin, Url};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, Weak};

#[derive(Clone, Debug)]
pub enum WebAuthnOperation {
    Create {
        rp_name: String, user_id: Vec<u8>, name: String, display_name: String,
        resident: bool, platform: Option<bool>, exclude: Vec<Vec<u8>>,
    },
    Get { allow: Vec<Vec<u8>> },
}

#[derive(Clone, Debug)]
pub struct WebAuthnRequest {
    pub origin: Origin,
    /// Present only when at least one ancestor has another origin.
    pub top_origin: Option<Origin>,
    pub rp_id: String,
    pub challenge: Vec<u8>,
    pub require_uv: bool,
    pub operation: WebAuthnOperation,
}

#[derive(Debug)]
pub struct WebAuthnCredential {
    pub id: Vec<u8>,
    pub client_data: Vec<u8>,
    pub response: WebAuthnResponse,
}

#[derive(Debug)]
pub enum WebAuthnResponse {
    Attestation { object: Vec<u8>, auth_data: Vec<u8>, public_key_spki: Vec<u8> },
    Assertion { auth_data: Vec<u8>, signature: Vec<u8>, user_handle: Option<Vec<u8>> },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WebAuthnError { Security, NotAllowed, InvalidState, NotSupported, Data }

impl WebAuthnError {
    fn exception(self, vm: &mut Vm, h: &WebHost) -> JsException {
        let name = match self {
            Self::Security => "SecurityError",
            Self::NotAllowed => "NotAllowedError",
            Self::InvalidState => "InvalidStateError",
            Self::NotSupported => "NotSupportedError",
            Self::Data => "DataError",
        };
        h.dom_exception(vm, name, "Public key credential request failed")
    }
}

impl WebAuthnRequest {
    /// Scope a credential to a domain, never an IP, URL, opaque origin, or
    /// public suffix shared by multiple sites.
    pub fn rp_id_for(origin: &Origin, requested: Option<&str>) -> Result<String, WebAuthnError> {
        let err = WebAuthnError::Security;
        let Origin::Tuple { scheme, host, .. } = origin else { return Err(err) };
        if !(scheme == "https" || (scheme == "http" && host == "localhost")) { return Err(err); }
        let name = requested.unwrap_or(host);
        if name.chars().any(|c| c.is_ascii() && !c.is_ascii_alphanumeric() && !matches!(c, '-' | '.')) {
            return Err(err);
        }
        let url = Url::parse(&format!("https://{name}")).map_err(|_| err)?;
        let Some(Host::Domain(rp)) = url.host() else { return Err(err) };
        if rp.len() > 253 || rp.split('.').any(|l| l.is_empty() || l.len() > 63 || l.starts_with('-') || l.ends_with('-')) {
            return Err(err);
        }
        if rp != host && !host.strip_suffix(rp.as_str()).is_some_and(|p| p.ends_with('.')) { return Err(err); }
        if rp != "localhost" && registrable_domain(rp).is_none() { return Err(err); }
        Ok(rp.to_string())
    }
}

pub trait WebAuthnHost: Send + Sync {
    /// Bridges with no platform picker require a fresh user gesture before
    /// the first contact with a device.
    fn requires_activation(&self) -> bool { false }
    fn perform(&self, request: WebAuthnRequest) -> Result<WebAuthnCredential, WebAuthnError>;
}

// Use the live profile handle, not a path or a renderer-selected origin. A
// navigation replaces WebHost, while RuntimeConfig retains the profile handle.
static HOSTS: LazyLock<Mutex<HashMap<usize, Weak<dyn WebAuthnHost>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[must_use]
pub struct WebAuthnRegistration {
    profile: Arc<ProfileId>,
    host: Arc<dyn WebAuthnHost>,
}

pub fn attach_webauthn(profile: &Arc<ProfileId>, host: Arc<dyn WebAuthnHost>) -> WebAuthnRegistration {
    HOSTS.lock().unwrap_or_else(|e| e.into_inner()).insert(Arc::as_ptr(profile) as usize, Arc::downgrade(&host));
    WebAuthnRegistration { profile: profile.clone(), host }
}

impl Drop for WebAuthnRegistration {
    fn drop(&mut self) {
        let mut hosts = HOSTS.lock().unwrap_or_else(|e| e.into_inner());
        let key = Arc::as_ptr(&self.profile) as usize;
        if hosts.get(&key).is_some_and(|h| h.ptr_eq(&Arc::downgrade(&self.host))) { hosts.remove(&key); }
    }
}

fn secure(h: &WebHost, doc: NodeId) -> bool {
    if doc == h.page.doc { makepad_web_net::is_potentially_trustworthy(&h.page.url) }
    else { h.doc_policy(doc).secure }
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    if !secure(h, h.page.doc) { return; }
    let container = define_interface(vm, h, "CredentialsContainer", "", illegal);
    define_interface(vm, h, "Credential", "", illegal);
    let pk = define_interface(vm, h, "PublicKeyCredential", "Credential", illegal);
    define_interface(vm, h, "AuthenticatorResponse", "", illegal);
    let att = define_interface(vm, h, "AuthenticatorAttestationResponse", "AuthenticatorResponse", illegal);
    define_interface(vm, h, "AuthenticatorAssertionResponse", "AuthenticatorResponse", illegal);
    let owner = h.navigator_obj.expect("Navigator installed");
    vm.host_internal_mut(owner).unwrap().resize(CREDENTIALS + 1, JsValue::UNDEFINED);
    vm.register_host_class("AuthenticatorAttestationResponse");
    let class = vm.register_host_class("CredentialsContainer");
    let obj = vm.alloc_host_object(Some(container), class, 0, vec![JsValue::from_obj(owner)]);
    vm.host_internal_mut(owner).unwrap()[CREDENTIALS] = JsValue::from_obj(obj);
    accessor(vm, h.proto(vm, "Navigator"), "credentials", Some(|cx, t, _| with_host(cx, |vm, h| {
        let doc = navigator_doc(vm, h, t)?;
        Ok(if secure(h, doc) { internal(vm, t, CREDENTIALS) } else { JsValue::UNDEFINED })
    })), None);
    method(vm, container, "create", 0, |cx, t, args| invoke(cx, t, arg(args, 0), true));
    method(vm, container, "get", 0, |cx, t, args| invoke(cx, t, arg(args, 0), false));
    method(vm, pk, "getClientExtensionResults", 0, |cx, _, _| Ok(JsValue::from_obj(cx.vm.new_object())));
    // Sites probe these before offering passkeys. No platform authenticator or conditional
    // (autofill) mediation is offered, so they fall back to their other sign-in.
    let class = own(vm, pk, "constructor").as_obj().expect("PublicKeyCredential constructor");
    method(vm, class, "isUserVerifyingPlatformAuthenticatorAvailable", 0, |cx, _, _| Capability::from_result(cx, Ok(JsValue::FALSE)));
    method(vm, class, "isConditionalMediationAvailable", 0, |cx, _, _| Capability::from_result(cx, Ok(JsValue::FALSE)));
    method(vm, class, "getClientCapabilities", 0, client_capabilities);
    method(vm, att, "getAuthenticatorData", 0, |cx, t, _| response_slot(cx, t, 0));
    method(vm, att, "getPublicKey", 0, |cx, t, _| response_slot(cx, t, 1));
    method(vm, att, "getPublicKeyAlgorithm", 0, |cx, t, _| {
        response_slot(cx, t, 0)?;
        Ok(JsValue::number(-7.))
    });
    method(vm, att, "getTransports", 0, |cx, t, _| {
        response_slot(cx, t, 0)?;
        Ok(JsValue::from_obj(cx.vm.new_array(vec![])))
    });
}

/// `PublicKeyCredential.getClientCapabilities()`: every capability of WebAuthn Level 3, in key
/// order, and none supported (no hybrid transport, signals, related origins or extensions).
fn client_capabilities(cx: &mut JsContext, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    const CAPABILITIES: [&str; 9] = ["conditionalCreate", "conditionalGet", "hybridTransport",
        "passkeyPlatformAuthenticator", "relatedOrigins", "signalAllAcceptedCredentials",
        "signalCurrentUserDetails", "signalUnknownCredential", "userVerifyingPlatformAuthenticator"];
    let record = cx.vm.new_object();
    cx.root(JsValue::from_obj(record));
    for key in CAPABILITIES { field(cx.vm, record, key, JsValue::FALSE); }
    Capability::from_result(cx, Ok(JsValue::from_obj(record)))
}

fn response_slot(cx: &mut JsContext, t: JsValue, i: usize) -> JsResult<JsValue> {
    let (vm, _) = host_parts(cx)?;
    if !t.as_obj().and_then(|o| vm.host_data(o)).is_some_and(|(class, _)|
        vm.host_classes[class.0 as usize].name == "AuthenticatorAttestationResponse")
    {
        return Err(vm.type_error("Illegal invocation"));
    }
    Ok(internal(vm, t, i))
}

fn required(cx: &mut JsContext, obj: JsValue, key: &str) -> JsResult<JsValue> {
    let v = prop(cx, obj, key)?;
    if v.is_undefined() { return Err(cx.vm.type_error("Missing public key credential option")); }
    cx.root(v);
    Ok(v)
}

fn string(cx: &mut JsContext, obj: JsValue, key: &str) -> JsResult<String> {
    let v = required(cx, obj, key)?;
    Ok(cx.to_string(v)?.to_string())
}

fn bytes(cx: &mut JsContext, obj: JsValue, key: &str) -> JsResult<Vec<u8>> {
    let v = required(cx, obj, key)?;
    cx.vm.as_bytes_view(v).map(<[u8]>::to_vec).ok_or_else(|| cx.vm.type_error("Expected BufferSource"))
}

fn descriptors(cx: &mut JsContext, options: JsValue, key: &str) -> JsResult<Vec<Vec<u8>>> {
    let v = prop(cx, options, key)?;
    let mut ids = Vec::new();
    if !v.is_undefined() {
        cx.root(v);
        for_each_iterable(cx, v, |cx, entry| {
            if string(cx, entry, "type")? != "public-key" { return Err(cx.vm.type_error("Unknown credential type")); }
            ids.push(bytes(cx, entry, "id")?);
            Ok(())
        })?;
    }
    Ok(ids)
}

fn request(cx: &mut JsContext, this: JsValue, options: JsValue, create: bool) -> JsResult<WebAuthnRequest> {
    let pk = required(cx, options, "publicKey")?;
    let challenge = bytes(cx, pk, "challenge")?;
    let (rp, uv, operation) = if create {
        let rp = required(cx, pk, "rp")?;
        let user = required(cx, pk, "user")?;
        let user_id = bytes(cx, user, "id")?;
        if !(1..=64).contains(&user_id.len()) { return Err(cx.vm.type_error("Invalid user handle length")); }
        let params = required(cx, pk, "pubKeyCredParams")?;
        let mut es256 = false;
        let mut empty = true;
        for_each_iterable(cx, params, |cx, entry| {
            empty = false;
            let alg = required(cx, entry, "alg")?;
            es256 |= string(cx, entry, "type")? == "public-key" && cx.to_number(alg)? == -7.;
            Ok(())
        })?;
        if !es256 && !empty { return with_host(cx, |vm, h| Err(WebAuthnError::NotSupported.exception(vm, h))); }
        let selection = prop(cx, pk, "authenticatorSelection")?;
        cx.root(selection);
        let (resident, platform, uv) = if !selection.is_nullish() {
            let attachment = prop(cx, selection, "authenticatorAttachment")?;
            let platform = if attachment.is_undefined() { None } else {
                match cx.to_string(attachment)?.as_ref() {
                    "platform" => Some(true),
                    "cross-platform" => Some(false),
                    _ => return Err(cx.vm.type_error("Unknown authenticator attachment")),
                }
            };
            let rk = prop(cx, selection, "residentKey")?;
            let resident = if rk.is_undefined() {
                let v = prop(cx, selection, "requireResidentKey")?;
                cx.vm.truthy(v)
            } else { matches!(cx.to_string(rk)?.as_ref(), "required" | "preferred") };
            (resident, platform, prop(cx, selection, "userVerification")?)
        } else { (false, None, JsValue::UNDEFINED) };
        cx.root(uv);
        let op = WebAuthnOperation::Create {
            rp_name: string(cx, rp, "name")?, user_id, name: string(cx, user, "name")?,
            display_name: string(cx, user, "displayName")?, resident, platform, exclude: descriptors(cx, pk, "excludeCredentials")?,
        };
        (prop(cx, rp, "id")?, uv, op)
    } else {
        let op = WebAuthnOperation::Get { allow: descriptors(cx, pk, "allowCredentials")? };
        let uv = prop(cx, pk, "userVerification")?;
        cx.root(uv);
        (prop(cx, pk, "rpId")?, uv, op)
    };
    let requested = if rp.is_undefined() { None } else { Some(cx.to_string(rp)?.to_string()) };
    let require_uv = !uv.is_undefined() && cx.to_string(uv)?.as_ref() == "required";
    // IDL conversion above can run page script, including navigation.
    let (vm, h) = host_parts(cx)?;
    if !this.is_object() { return Err(vm.type_error("Illegal invocation")); }
    let nav = internal(vm, this, 0);
    let doc = navigator_doc(vm, h, nav)?;
    if internal(vm, nav, CREDENTIALS) != this { return Err(vm.type_error("Illegal invocation")); }
    if !h.is_active_doc(doc) || !secure(h, doc) || h.doc_realm_id(doc) != vm.current_realm() {
        return Err(WebAuthnError::NotAllowed.exception(vm, h));
    }
    let origin = h.document_origin(doc);
    let feature = if create { "publickey-credentials-create" } else { "publickey-credentials-get" };
    if !h.inherits_feature(doc, feature, false)
        || h.declared_permissions(doc).and_then(|p| p.allows(feature, &origin, &origin)) == Some(false)
    {
        return Err(WebAuthnError::NotAllowed.exception(vm, h));
    }
    let mut ancestor = doc;
    let mut cross = false;
    while let Some(frame) = h.frames.frame_of_doc(ancestor) {
        if h.frames.popups.contains_key(&frame) { break; }
        ancestor = h.owner_document(frame);
        cross |= !origin.same_origin(&h.document_origin(ancestor));
    }
    let rp_id = WebAuthnRequest::rp_id_for(&origin, requested.as_deref()).map_err(|e| e.exception(vm, h))?;
    let top_origin = cross.then(|| h.document_origin(ancestor));
    Ok(WebAuthnRequest { origin, top_origin, rp_id, challenge, require_uv, operation })
}

pub(crate) struct Reply {
    signal: Option<u64>,
    result: Result<WebAuthnCredential, WebAuthnError>,
}

fn invoke(cx: &mut JsContext, this: JsValue, options: JsValue, create: bool) -> JsResult<JsValue> {
    Capability::start(cx, |cx, cap| {
        let signal = crate::abort_js::parse_signal_opt(cx, options)?;
        let req = request(cx, this, options, create)?;
        let host = with_host(cx, |vm, h| {
            check_abort(h, signal)?;
            let key = Arc::as_ptr(&h.config.profile_id) as usize;
            let host = HOSTS.lock().unwrap_or_else(|e| e.into_inner()).get(&key).and_then(Weak::upgrade)
                .ok_or_else(|| WebAuthnError::NotAllowed.exception(vm, h))?;
            if (host.requires_activation() || (create && req.top_origin.is_some())) && !h.consume_user_activation() {
                return Err(WebAuthnError::NotAllowed.exception(vm, h));
            }
            Ok(host)
        })?;
        crate::subtle_js::submit_webauthn(cx, cap, move || Reply { signal, result: host.perform(req) })
    })
}

fn check_abort(h: &WebHost, signal: Option<u64>) -> JsResult<()> {
    if let Some(reason) = signal.and_then(|id| h.host_aborts.get(&id)).and_then(|s| s.reason) {
        return Err(JsException::Thrown(reason));
    }
    Ok(())
}

pub(crate) fn finish(vm: &mut Vm, h: &mut WebHost, reply: Reply) -> JsResult<JsValue> {
    check_abort(h, reply.signal)?;
    let credential = reply.result.map_err(|e| e.exception(vm, h))?;
    let mark = vm.temp_roots.len();
    let obj = vm.alloc_ordinary(Some(h.proto(vm, "PublicKeyCredential")));
    vm.temp_roots.push(JsValue::from_obj(obj));
    let id = String::from_utf8(base64_encode(&credential.id, &BASE64_URL_SAFE)).unwrap();
    crate::platform_js::strings(vm, obj, &[("id", id.trim_end_matches('=')), ("type", "public-key")]);
    fn buffer(vm: &mut Vm, o: ObjId, key: &str, data: Vec<u8>) {
        let value = JsValue::from_obj(vm.new_array_buffer(data));
        field(vm, o, key, value);
    }
    buffer(vm, obj, "rawId", credential.id);
    field(vm, obj, "authenticatorAttachment", JsValue::NULL);
    let response = match credential.response {
        WebAuthnResponse::Attestation { object, auth_data, public_key_spki } => {
            let auth = JsValue::from_obj(vm.new_array_buffer(auth_data));
            vm.temp_roots.push(auth);
            let key = JsValue::from_obj(vm.new_array_buffer(public_key_spki));
            vm.temp_roots.push(key);
            let class = vm.find_host_class("AuthenticatorAttestationResponse").expect("registered response");
            let r = vm.alloc_host_object(Some(h.proto(vm, "AuthenticatorAttestationResponse")), class, 0, vec![auth, key]);
            vm.temp_roots.push(JsValue::from_obj(r));
            buffer(vm, r, "attestationObject", object);
            r
        }
        WebAuthnResponse::Assertion { auth_data, signature, user_handle } => {
            let r = vm.alloc_ordinary(Some(h.proto(vm, "AuthenticatorAssertionResponse")));
            vm.temp_roots.push(JsValue::from_obj(r));
            buffer(vm, r, "authenticatorData", auth_data);
            buffer(vm, r, "signature", signature);
            if let Some(user) = user_handle { buffer(vm, r, "userHandle", user); }
            else { field(vm, r, "userHandle", JsValue::NULL); }
            r
        }
    };
    buffer(vm, response, "clientDataJSON", credential.client_data);
    field(vm, obj, "response", JsValue::from_obj(response));
    vm.temp_roots.truncate(mark);
    Ok(JsValue::from_obj(obj))
}
