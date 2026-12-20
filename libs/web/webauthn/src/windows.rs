//! Windows WebAuthn API v1. The OS owns the picker, Hello prompt and
//! credentials. Expose only the version-one prefix of its response buffers.
use crate::{protocol, Credential, Error::{Data, NotAllowed}, Operation, Request, Result};
use makepad_web_runtime::WebAuthnHost;
use std::ffi::c_void;
use std::ptr::{null, null_mut};

type Wide = *const u16;
type Window = *mut c_void;
#[repr(C)]
struct Party { version: u32, id: Wide, name: Wide, icon: Wide }
#[repr(C)]
struct User { version: u32, len: u32, id: *const u8, name: Wide, icon: Wide, display: Wide }
#[repr(C)]
struct Client { version: u32, len: u32, json: *const u8, hash: Wide }
#[repr(C)]
struct Id { version: u32, len: u32, id: *const u8, kind: Wide }
#[repr(C)]
struct Parameter { version: u32, kind: Wide, algorithm: i32 }
#[repr(C)]
struct List<T> { len: u32, values: *const T }
#[repr(C)]
struct Create {
    version: u32, timeout: u32, exclude: List<Id>, extensions: List<c_void>, attachment: u32,
    resident: i32, uv: u32, attestation: u32, flags: u32,
}
#[repr(C)]
struct Get {
    version: u32, timeout: u32, allow: List<Id>, extensions: List<c_void>, attachment: u32, uv: u32, flags: u32,
}
#[repr(C)]
struct Attestation { version: u32, format: Wide, auth_len: u32, auth: *const u8 }
#[repr(C)]
struct Assertion {
    version: u32, auth_len: u32, auth: *const u8, sig_len: u32, sig: *const u8,
    credential: Id, user_len: u32, user: *const u8,
}

#[link(name = "webauthn")]
unsafe extern "system" {
    fn WebAuthNAuthenticatorMakeCredential(owner: Window, rp: *const Party, user: *const User, params: *const List<Parameter>,
        client: *const Client, options: *const Create, result: *mut *mut Attestation) -> i32;
    fn WebAuthNAuthenticatorGetAssertion(owner: Window, rp: Wide, client: *const Client,
        options: *const Get, result: *mut *mut Assertion) -> i32;
    fn WebAuthNFreeCredentialAttestation(value: *mut Attestation);
    fn WebAuthNFreeAssertion(value: *mut Assertion);
}
#[link(name = "user32")]
unsafe extern "system" {
    fn GetForegroundWindow() -> Window;
    fn GetWindowThreadProcessId(window: Window, pid: *mut u32) -> u32;
}

fn wide(text: &str) -> Result<Vec<u16>> {
    if text.contains('\0') { return Err(Data); }
    Ok(text.encode_utf16().chain([0]).collect())
}

fn len<T>(values: &[T]) -> Result<u32> { u32::try_from(values.len()).map_err(|_| Data) }

unsafe fn copy(data: *const u8, size: u32) -> Result<Vec<u8>> {
    if size == 0 { return Ok(vec![]); }
    if data.is_null() || size as usize > isize::MAX as usize { return Err(Data); }
    // SAFETY: the caller holds the Windows response containing this byte
    // range until the owned copy is complete.
    Ok(unsafe { std::slice::from_raw_parts(data, size as usize) }.to_vec())
}

pub(crate) struct Hello;
impl WebAuthnHost for Hello {
    fn requires_activation(&self) -> bool { true }

    fn perform(&self, req: Request) -> Result<Credential> {
        let json = protocol::client_data(&req)?;
        let rp_id = wide(&req.rp_id)?;
        let kind = wide("public-key")?;
        let hash = wide("SHA-256")?;
        let client = Client { version: 1, len: len(&json)?, json: json.as_ptr(), hash: hash.as_ptr() };
        let ids = match &req.operation { Operation::Create { exclude, .. } => exclude, Operation::Get { allow } => allow };
        let ids = ids.iter().map(|id| Ok(Id { version: 1, len: len(id)?, id: id.as_ptr(), kind: kind.as_ptr() }))
            .collect::<Result<Vec<_>>>()?;
        let list = List { len: len(&ids)?, values: if ids.is_empty() { null() } else { ids.as_ptr() } };
        let extensions = List { len: 0, values: null() };
        let uv = if req.require_uv { 1 } else { 2 };
        let mut pid = 0;
        // SAFETY: the owning PID output points to a live u32. HWND is an
        // opaque handle checked by Windows, never dereferenced here.
        let owner = unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.is_null() || GetWindowThreadProcessId(hwnd, &mut pid) == 0 || pid != std::process::id() {
                return Err(NotAllowed);
            }
            hwnd
        };
        match &req.operation {
            Operation::Create { rp_name, user_id, name, display_name, resident, platform, .. } => {
                let rp_name = wide(rp_name)?;
                let name = wide(name)?;
                let display = wide(display_name)?;
                let rp = Party { version: 1, id: rp_id.as_ptr(), name: rp_name.as_ptr(), icon: null() };
                let user = User { version: 1, len: len(user_id)?, id: user_id.as_ptr(), name: name.as_ptr(), icon: null(), display: display.as_ptr() };
                let param = Parameter { version: 1, kind: kind.as_ptr(), algorithm: -7 };
                let params = List { len: 1, values: &param };
                let attachment = match platform { None => 0, Some(true) => 1, Some(false) => 2 };
                let options = Create { version: 1, timeout: 0, exclude: list, extensions, attachment,
                    resident: i32::from(*resident), uv, attestation: 1, flags: 0 };
                let mut out = null_mut();
                // SAFETY: all v1 input records, arrays and terminated wide
                // strings live through the synchronous call. Windows owns a
                // successful result and its buffers until the matching free.
                let auth = unsafe {
                    if WebAuthNAuthenticatorMakeCredential(owner, &rp, &user, &params, &client, &options, &mut out) < 0
                        || out.is_null() { return Err(NotAllowed); }
                    let data = copy((*out).auth, (*out).auth_len);
                    WebAuthNFreeCredentialAttestation(out);
                    data?
                };
                protocol::platform_attestation(&req, json, &auth)
            }
            Operation::Get { .. } => {
                let options = Get { version: 1, timeout: 0, allow: list, extensions, attachment: 0, uv, flags: 0 };
                let mut out = null_mut();
                // SAFETY: Windows borrows our v1 request for the duration of
                // this call. Copy its response ranges before freeing once.
                let (id, auth, sig, user) = unsafe {
                    if WebAuthNAuthenticatorGetAssertion(owner, rp_id.as_ptr(), &client, &options, &mut out) < 0
                        || out.is_null() { return Err(NotAllowed); }
                    let value = &*out;
                    let data = (copy(value.credential.id, value.credential.len), copy(value.auth, value.auth_len),
                        copy(value.sig, value.sig_len), copy(value.user, value.user_len));
                    WebAuthNFreeAssertion(out);
                    data
                };
                protocol::platform_assertion(&req, json, &id?, &auth?, &sig?, &user?)
            }
        }
    }
}
