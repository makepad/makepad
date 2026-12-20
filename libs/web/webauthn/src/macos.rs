//! AuthenticationServices browser requests. The main thread presents a
//! system sheet and copies its result. Only the crypto worker waits.
use crate::{protocol, Credential, Error::{Data, NotAllowed, NotSupported}, Operation, Request, Result};
use makepad_apple_sys::*;
use makepad_web_runtime::WebAuthnHost;
use std::cell::RefCell;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SecTaskCreateFromSelf(allocator: *const c_void) -> *const c_void;
    fn SecTaskCopyValueForEntitlement(task: *const c_void, name: ObjcId, error: *mut *const c_void) -> *const c_void;
}

#[link(name = "AuthenticationServices", kind = "framework")]
unsafe extern "C" {
    static ASAuthorizationPublicKeyCredentialUserVerificationPreferenceRequired: ObjcId;
}

enum Payload {
    Attestation(Vec<u8>),
    Assertion { auth: Vec<u8>, sig: Vec<u8>, user: Vec<u8> },
}

struct Response {
    id: Vec<u8>,
    json: Vec<u8>,
    payload: Payload,
}

struct Job {
    request: Request,
    reply: mpsc::SyncSender<Result<Response>>,
    deadline: Instant,
}

struct Sheet {
    job: Arc<Job>,
    window: RcObjcId,
    controller: RcObjcId,
    _delegate: RcObjcId,
}

thread_local! {
    static SHEET: RefCell<Option<Sheet>> = const { RefCell::new(None) };
}

fn enqueue(f: impl Fn() + Send + 'static) {
    // SAFETY: NSOperationQueue copies the block, which owns its captures.
    unsafe {
        let queue: ObjcId = msg_send![class!(NSOperationQueue), mainQueue];
        let body = objc_block!(move || { f(); });
        let () = msg_send![queue, addOperationWithBlock: &body];
    }
}

fn entitled() -> bool {
    let name = str_to_nsstring("com.apple.developer.web-browser.public-key-credential");
    // SAFETY: SecTask borrows the autoreleased NSString. Its two owned CF
    // results are each released once, including on denial.
    unsafe {
        let task = SecTaskCreateFromSelf(std::ptr::null());
        if task.is_null() { return false; }
        let value = SecTaskCopyValueForEntitlement(task, name, std::ptr::null_mut());
        CFRelease(task);
        if value.is_null() { return false; }
        let allowed = value == kCFBooleanTrue;
        CFRelease(value);
        allowed
    }
}

fn owned(object: ObjcId) -> Result<RcObjcId> {
    NonNull::new(object).map(RcObjcId::from_owned).ok_or(NotSupported)
}

fn data(bytes: &[u8]) -> ObjcId {
    // SAFETY: NSData copies the requested bytes before returning.
    unsafe { msg_send![class!(NSData), dataWithBytes: bytes.as_ptr() length: bytes.len()] }
}

fn copy(value: ObjcId) -> Result<Vec<u8>> {
    if value == nil { return Err(Data); }
    // SAFETY: only called on the immutable NSData returned by the live
    // credential. Copy immediately, never retaining its borrowed pointer.
    unsafe {
        let len: usize = msg_send![value, length];
        if len == 0 { return Ok(vec![]); }
        let p: *const u8 = msg_send![value, bytes];
        if p.is_null() || len > isize::MAX as usize { return Err(Data); }
        Ok(std::slice::from_raw_parts(p, len).to_vec())
    }
}

fn extract(authorization: ObjcId) -> Result<Response> {
    // SAFETY: the authorization object is borrowed during its successful
    // delegate callback. Check its credential class before each selector.
    unsafe {
        let key: ObjcId = msg_send![authorization, credential];
        let registration: BOOL = msg_send![key, isKindOfClass: class!(ASAuthorizationPlatformPublicKeyCredentialRegistration)];
        let assertion: BOOL = msg_send![key, isKindOfClass: class!(ASAuthorizationPlatformPublicKeyCredentialAssertion)];
        let payload = if registration == YES {
            Payload::Attestation(copy(msg_send![key, rawAttestationObject])?)
        } else if assertion == YES {
            Payload::Assertion { auth: copy(msg_send![key, rawAuthenticatorData])?,
                sig: copy(msg_send![key, signature])?, user: copy(msg_send![key, userID])? }
        } else { return Err(NotAllowed) };
        Ok(Response { id: copy(msg_send![key, credentialID])?, json: copy(msg_send![key, rawClientDataJSON])?, payload })
    }
}

fn complete(controller: ObjcId, result: Result<Response>) {
    SHEET.with(|slot| {
        if slot.borrow().as_ref().is_some_and(|s| s.controller.as_id() == controller) {
            if let Some(sheet) = slot.take() {
                let _ = sheet.job.reply.try_send(result);
                // Retain both objects until their delegate call returns.
                enqueue(move || { let _ = &sheet; });
            }
        }
    });
}

fn delegate_class() -> Result<&'static Class> {
    extern "C" fn success(_: &Object, _: Sel, controller: ObjcId, authorization: ObjcId) {
        complete(controller, extract(authorization));
    }
    extern "C" fn failure(_: &Object, _: Sel, controller: ObjcId, _: ObjcId) {
        complete(controller, Err(NotAllowed));
    }
    extern "C" fn anchor(_: &Object, _: Sel, controller: ObjcId) -> ObjcId {
        SHEET.with(|slot| slot.borrow().as_ref().filter(|s| s.controller.as_id() == controller)
            .map_or(nil, |s| s.window.as_id()))
    }
    let name = "MakepadPasskeyDelegate";
    if let Some(class) = Class::get(name) { return Ok(class); }
    let mut decl = ClassDecl::new(name, class!(NSObject)).ok_or(NotSupported)?;
    for protocol in ["ASAuthorizationControllerDelegate", "ASAuthorizationControllerPresentationContextProviding"] {
        decl.add_protocol(Protocol::get(protocol).ok_or(NotSupported)?);
    }
    // SAFETY: signatures match the two AuthenticationServices protocols.
    // The delegate has no Rust ivars. Its retained state lives in SHEET.
    unsafe {
        decl.add_method(sel!(authorizationController:didCompleteWithAuthorization:), success as extern "C" fn(&Object, Sel, ObjcId, ObjcId));
        decl.add_method(sel!(authorizationController:didCompleteWithError:), failure as extern "C" fn(&Object, Sel, ObjcId, ObjcId));
        decl.add_method(sel!(presentationAnchorForAuthorizationController:), anchor as extern "C" fn(&Object, Sel, ObjcId) -> ObjcId);
    }
    Ok(decl.register())
}

fn descriptors(ids: &[Vec<u8>]) -> Result<ObjcId> {
    // SAFETY: the array retains every initialized descriptor until the
    // request copies it, within the main queue's autorelease scope.
    unsafe {
        let list: ObjcId = msg_send![class!(NSMutableArray), array];
        for id in ids {
            let item: ObjcId = msg_send![class!(ASAuthorizationPlatformPublicKeyCredentialDescriptor), alloc];
            let item = owned(msg_send![item, initWithCredentialID: data(id)])?;
            let () = msg_send![list, addObject: item.as_id()];
        }
        Ok(list)
    }
}

fn present(job: Arc<Job>) -> Result<()> {
    if Instant::now() >= job.deadline || SHEET.with(|slot| slot.borrow().is_some()) { return Err(NotAllowed); }
    let req = &job.request;
    let client = Class::get("ASPublicKeyCredentialClientData").ok_or(NotSupported)?;
    let delegate = delegate_class()?;
    // SAFETY: main queue only. The credential manager has granted browser
    // access. Retain the live key window, controller and weak delegate before
    // presentation, and transfer ownership to the completion callback.
    unsafe {
        let app: ObjcId = msg_send![class!(NSApplication), sharedApplication];
        let window: ObjcId = msg_send![app, keyWindow];
        let window = RcObjcId::from_unowned(NonNull::new(window).ok_or(NotAllowed)?);
        let provider: ObjcId = msg_send![class!(ASAuthorizationPlatformPublicKeyCredentialProvider), alloc];
        let provider = owned(msg_send![provider, initWithRelyingPartyIdentifier: str_to_nsstring(&req.rp_id)])?;
        let info: ObjcId = msg_send![client, alloc];
        let info = owned(msg_send![info, initWithChallenge: data(&req.challenge) origin: str_to_nsstring(&req.origin.to_string())])?;
        let cross = if let Some(top) = &req.top_origin {
            let can_set: BOOL = msg_send![info.as_id(), respondsToSelector: sel!(setTopOrigin:)];
            if can_set != YES { return Err(NotSupported); }
            let () = msg_send![info.as_id(), setTopOrigin: str_to_nsstring(&top.to_string())];
            1isize
        } else { 2isize };
        let () = msg_send![info.as_id(), setCrossOrigin: cross];
        let request: ObjcId = match &req.operation {
            Operation::Create { name, display_name, user_id, exclude, .. } => {
                let r: ObjcId = msg_send![provider.as_id(), createCredentialRegistrationRequestWithClientData: info.as_id()
                    name: str_to_nsstring(name) userID: data(user_id)];
                let () = msg_send![r, setDisplayName: str_to_nsstring(display_name)];
                let () = msg_send![r, setExcludedCredentials: descriptors(exclude)?];
                r
            }
            Operation::Get { allow } => {
                let r: ObjcId = msg_send![provider.as_id(), createCredentialAssertionRequestWithClientData: info.as_id()];
                let () = msg_send![r, setAllowedCredentials: descriptors(allow)?];
                r
            }
        };
        if request == nil { return Err(NotAllowed); }
        if req.require_uv {
            let () = msg_send![request, setUserVerificationPreference: ASAuthorizationPublicKeyCredentialUserVerificationPreferenceRequired];
        }
        let requests: ObjcId = msg_send![class!(NSArray), arrayWithObject: request];
        let controller: ObjcId = msg_send![class!(ASAuthorizationController), alloc];
        let controller = owned(msg_send![controller, initWithAuthorizationRequests: requests])?;
        let delegate = owned(msg_send![delegate, new])?;
        let id = controller.as_id();
        let () = msg_send![id, setDelegate: delegate.as_id()];
        let () = msg_send![id, setPresentationContextProvider: delegate.as_id()];
        SHEET.with(|slot| slot.replace(Some(Sheet { job, window, controller, _delegate: delegate })));
        let () = msg_send![id, performRequests];
    }
    Ok(())
}

fn authorize(job: Arc<Job>) -> Result<()> {
    if !entitled() || Instant::now() >= job.deadline { return Err(NotAllowed); }
    let manager = Class::get("ASAuthorizationWebBrowserPublicKeyCredentialManager").ok_or(NotSupported)?;
    // SAFETY: called on the main queue after the entitlement check. A
    // not-determined request copies the completion block and its Arc.
    unsafe {
        let manager = owned(msg_send![manager, new])?;
        let state: isize = msg_send![manager.as_id(), authorizationStateForPlatformCredentials];
        match state {
            0 => present(job),
            2 => {
                let block = objc_block!(move |decision: isize| {
                    let job = job.clone();
                    enqueue(move || {
                        let outcome = if decision == 0 { present(job.clone()) } else { Err(NotAllowed) };
                        if let Err(e) = outcome { let _ = job.reply.try_send(Err(e)); }
                    });
                });
                let () = msg_send![manager.as_id(), requestAuthorizationForPublicKeyCredentials: &block];
                Ok(())
            }
            _ => Err(NotAllowed),
        }
    }
}

pub(crate) struct Passkeys;

impl WebAuthnHost for Passkeys {
    fn requires_activation(&self) -> bool { true }

    fn perform(&self, request: Request) -> Result<Credential> {
        if matches!(request.operation, Operation::Create { platform: Some(false), .. }) { return Err(NotAllowed); }
        protocol::client_data(&request)?;
        let (reply, rx) = mpsc::sync_channel(1);
        let deadline = Instant::now() + Duration::from_secs(120);
        let job = Arc::new(Job { request, reply, deadline });
        let start = job.clone();
        enqueue(move || {
            if let Err(e) = authorize(start.clone()) { let _ = start.reply.try_send(Err(e)); }
        });
        let Ok(result) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) else {
            enqueue(move || SHEET.with(|slot| {
                if slot.borrow().as_ref().is_some_and(|s| Arc::ptr_eq(&s.job, &job)) {
                    if let Some(sheet) = slot.take() {
                        // SAFETY: the retained controller is still owned by this sheet.
                        unsafe { let () = msg_send![sheet.controller.as_id(), cancel]; }
                    }
                }
            }));
            return Err(NotAllowed);
        };
        let response = result?;
        let req = &job.request;
        protocol::check_client(req, &response.json)?;
        let credential = match (&req.operation, response.payload) {
            (Operation::Create { .. }, Payload::Attestation(object)) =>
                protocol::apple_attestation(req, response.json, &object)?,
            (Operation::Get { .. }, Payload::Assertion { auth, sig, user }) =>
                protocol::platform_assertion(req, response.json, &response.id, &auth, &sig, &user)?,
            _ => return Err(Data),
        };
        if credential.id != response.id { return Err(Data); }
        Ok(credential)
    }
}
