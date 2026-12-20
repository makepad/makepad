#![forbid(unsafe_code)]
//! WebAuthn client and verifier. The platform and the test authenticator
//! exchange the same CTAP2 command and status-prefixed CBOR response.
#[path = "cbor.rs"]
mod cbor;
#[path = "virtual_device.rs"]
mod virtual_device;

use cbor::{decode, take, Value, Value::*};
use makepad_base64::{base64_encode, BASE64_URL_SAFE};
use makepad_strict_json::{obj, s, Value as Json};
use makepad_web_crypto::{self as crypto, EcAlgKind, HashAlg, KeyAlgorithm, KeyFormat, KeyUsages, NamedCurve, StoredCryptoKey};
use makepad_web_runtime::WebAuthnHost;
pub use makepad_web_runtime::{
    WebAuthnCredential as Credential, WebAuthnError as Error, WebAuthnOperation as Operation,
    WebAuthnRequest as Request, WebAuthnResponse as Response,
};
pub use virtual_device::VirtualAuthenticator;
use Error::{Data, NotAllowed, NotSupported, Security};

pub type Result<T> = std::result::Result<T, Error>;
const MAKE_CREDENTIAL: u8 = 1;
const GET_ASSERTION: u8 = 2;
const GET_INFO: u8 = 4;
const UP: u8 = 0x01;
const UV: u8 = 0x04;
const AT: u8 = 0x40;
const ES256: KeyAlgorithm = KeyAlgorithm::Ec { kind: EcAlgKind::Ecdsa, curve: NamedCurve::P256 };

pub trait AuthenticatorBackend: Send + Sync {
    fn requires_activation(&self) -> bool { false }
    fn transact(&self, command: &[u8]) -> Result<Vec<u8>>;
}

pub struct Client<B>(pub B);

impl<B: AuthenticatorBackend> WebAuthnHost for Client<B> {
    fn requires_activation(&self) -> bool { self.0.requires_activation() }

    fn perform(&self, req: Request) -> Result<Credential> {
        if matches!(req.operation, Operation::Create { platform: Some(true), .. }) { return Err(NotAllowed); }
        let client_data = client_data(&req)?;
        let command = command(&req, &sha256(&client_data));
        let reply = self.0.transact(&command)?;
        let (status, payload) = reply.split_first().ok_or(Data)?;
        match *status {
            0 => (),
            0x19 => return Err(Error::InvalidState),
            0x26 | 0x2b => return Err(NotSupported),
            _ => return Err(NotAllowed),
        }
        finish(&req, client_data, decode(payload)?)
    }
}

#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn platform_attestation(req: &Request, json: Vec<u8>, auth: &[u8]) -> Result<Credential> {
    finish(req, json, Map(vec![(Int(1), Text("none")), (Int(2), Bytes(auth)), (Int(3), Map(vec![]))]))
}

#[cfg(target_os = "macos")]
pub(crate) fn apple_attestation(req: &Request, json: Vec<u8>, object: &[u8]) -> Result<Credential> {
    let att = decode(object)?;
    platform_attestation(req, json, att.get(Text("authData"))?.bytes()?)
}

#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn platform_assertion(req: &Request, json: Vec<u8>, id: &[u8], auth: &[u8], sig: &[u8], user: &[u8]) -> Result<Credential> {
    let mut result = vec![(Int(1), descriptor(id)), (Int(2), Bytes(auth)), (Int(3), Bytes(sig))];
    if !user.is_empty() { result.push((Int(4), Map(vec![(Text("id"), Bytes(user))]))); }
    finish(req, json, Map(result))
}

fn finish(req: &Request, client_data: Vec<u8>, response: Value<'_>) -> Result<Credential> {
    let (id, response) = match &req.operation {
        Operation::Create { exclude, .. } => {
            let mut auth_data = response.get(Int(2))?.bytes()?.to_vec();
            let (id, key, _) = registration(req, &auth_data)?;
            if exclude.contains(&id) { return Err(Error::InvalidState); }
            // Validate self-attestation when present. Suppress identifying
            // device statements and AAGUID under "none" conveyance.
            let fmt = response.get(Int(1))?.text()?;
            let stmt = response.get(Int(3))?;
            if fmt == "packed" && stmt.find(Text("x5c")).is_none() {
                check_packed(&key, stmt, &auth_data, &client_data)?;
            }
            auth_data[37..53].fill(0);
            let object = Map(vec![
                (Text("fmt"), Text("none")), (Text("attStmt"), Map(vec![])), (Text("authData"), Bytes(&auth_data)),
            ]).encode();
            let crypto::ExportData::Bytes(public_key_spki) = crypto::export_key(KeyFormat::Spki, &key).map_err(|_| Data)?
                else { return Err(Data) };
            (id, Response::Attestation { object, auth_data, public_key_spki })
        }
        Operation::Get { allow } => {
            let id = match response.find(Int(1)) {
                Some(desc) => descriptor_id(desc)?.to_vec(),
                None if allow.len() == 1 => allow[0].clone(),
                _ => return Err(Data),
            };
            if !allow.is_empty() && !allow.contains(&id) { return Err(NotAllowed); }
            let auth_data = response.get(Int(2))?.bytes()?.to_vec();
            header(req, &auth_data, false)?;
            let signature = response.get(Int(3))?.bytes()?.to_vec();
            raw_signature(&signature)?;
            let user_handle = response.find(Int(4)).map(|user| user.get(Text("id"))?.bytes().map(<[u8]>::to_vec)).transpose()?;
            if allow.is_empty() && user_handle.is_none() { return Err(Data); }
            (id, Response::Assertion { auth_data, signature, user_handle })
        }
    };
    Ok(Credential { id, client_data, response })
}

fn sha256(bytes: &[u8]) -> Vec<u8> { crypto::digest(HashAlg::Sha256, bytes) }

pub(crate) fn client_data(req: &Request) -> Result<Vec<u8>> {
    if req.rp_id != Request::rp_id_for(&req.origin, Some(&req.rp_id))? { return Err(Security); }
    let kind = match req.operation { Operation::Create { .. } => "webauthn.create", Operation::Get { .. } => "webauthn.get" };
    let challenge = String::from_utf8(base64_encode(&req.challenge, &BASE64_URL_SAFE)).map_err(|_| Data)?;
    let mut fields = vec![
        ("type", s(kind)), ("challenge", s(challenge.trim_end_matches('='))),
        ("origin", s(req.origin.to_string())), ("crossOrigin", Json::Bool(req.top_origin.is_some())),
    ];
    if let Some(top) = &req.top_origin { fields.push(("topOrigin", s(top.to_string()))); }
    Ok(obj(fields).to_json().into_bytes())
}

/// A platform may serialize its own JSON. Verify the ceremony fields
/// independently while retaining the exact bytes covered by the signature.
pub(crate) fn check_client(req: &Request, bytes: &[u8]) -> Result<()> {
    let canonical = client_data(req)?;
    if bytes == canonical { return Ok(()); }
    let expected = makepad_strict_json::parse(&canonical).map_err(|_| Data)?;
    let actual = makepad_strict_json::parse(bytes).map_err(|_| Data)?;
    for key in ["type", "challenge", "origin", "crossOrigin", "topOrigin"] {
        if expected.get(key) != actual.get(key) { return Err(Security); }
    }
    Ok(())
}

fn descriptor(id: &[u8]) -> Value<'_> {
    Map(vec![(Text("id"), Bytes(id)), (Text("type"), Text("public-key"))])
}

fn descriptor_id<'a>(desc: &Value<'a>) -> Result<&'a [u8]> {
    if desc.get(Text("type"))? != &Text("public-key") { return Err(Data); }
    desc.get(Text("id"))?.bytes()
}

fn command(req: &Request, hash: &[u8]) -> Vec<u8> {
    let mut options = vec![];
    if req.require_uv { options.push((Text("uv"), Bool(true))); }
    let (cmd, params) = match &req.operation {
        Operation::Create { rp_name, user_id, name, display_name, resident, exclude, .. } => {
            if *resident { options.push((Text("rk"), Bool(true))); }
            let mut params = vec![
                (Int(1), Bytes(hash)),
                (Int(2), Map(vec![(Text("id"), Text(&req.rp_id)), (Text("name"), Text(rp_name))])),
                (Int(3), Map(vec![(Text("id"), Bytes(user_id)), (Text("name"), Text(name)), (Text("displayName"), Text(display_name))])),
                (Int(4), Array(vec![Map(vec![(Text("type"), Text("public-key")), (Text("alg"), Int(-7))])])),
            ];
            if !exclude.is_empty() { params.push((Int(5), Array(exclude.iter().map(|id| descriptor(id)).collect()))); }
            if !options.is_empty() { params.push((Int(7), Map(options))); }
            (MAKE_CREDENTIAL, params)
        }
        Operation::Get { allow } => {
            let mut params = vec![(Int(1), Text(&req.rp_id)), (Int(2), Bytes(hash))];
            if !allow.is_empty() { params.push((Int(3), Array(allow.iter().map(|id| descriptor(id)).collect()))); }
            if !options.is_empty() { params.push((Int(5), Map(options))); }
            (GET_ASSERTION, params)
        }
    };
    let mut out = vec![cmd];
    out.extend(Map(params).encode());
    out
}

fn header(req: &Request, data: &[u8], attested: bool) -> Result<u32> {
    if data.len() < 37 || (!attested && data.len() != 37) { return Err(Data); }
    let flags = data[32];
    if data[..32] != sha256(req.rp_id.as_bytes()) || flags & UP == 0 || (req.require_uv && flags & UV == 0) {
        return Err(Security);
    }
    if (flags & AT != 0) != attested || flags & 0x80 != 0 || flags & 0x18 == 0x10 { return Err(Data); }
    Ok(u32::from_be_bytes(data[33..37].try_into().map_err(|_| Data)?))
}

fn registration(req: &Request, data: &[u8]) -> Result<(Vec<u8>, StoredCryptoKey, u32)> {
    let count = header(req, data, true)?;
    let mut src = data.get(53..).ok_or(Data)?;
    let size = u16::from_be_bytes(take(&mut src, 2)?.try_into().map_err(|_| Data)?);
    if !(1..=1023).contains(&size) { return Err(Data); }
    let id = take(&mut src, usize::from(size))?.to_vec();
    let cose = decode(src)?;
    if cose.get(Int(1))? != &Int(2) || cose.get(Int(3))? != &Int(-7) || cose.get(Int(-1))? != &Int(1) { return Err(Data); }
    let mut point = vec![4];
    for key in [-2, -3] {
        let coord = cose.get(Int(key))?.bytes()?;
        if coord.len() != 32 { return Err(Data); }
        point.extend_from_slice(coord);
    }
    let key = crypto::import_key(KeyFormat::Raw, &crypto::ImportData::Bytes(point), &ES256, true,
        KeyUsages(KeyUsages::VERIFY)).map_err(|_| Data)?;
    Ok((id, key, count))
}

// WebAuthn ES256 signatures are DER ECDSA-Sig-Value, WebCrypto uses r || s.
fn raw_signature(mut input: &[u8]) -> Result<[u8; 64]> {
    let tag = take(&mut input, 2)?;
    if tag[0] != 0x30 || usize::from(tag[1]) != input.len() { return Err(Data); }
    let mut out = [0; 64];
    for half in out.chunks_exact_mut(32) {
        let tag = take(&mut input, 2)?;
        let mut v = take(&mut input, usize::from(tag[1]))?;
        if tag[0] != 2 || v.is_empty() || v[0] >= 128 { return Err(Data); }
        if v[0] == 0 {
            v = &v[1..];
            if v.is_empty() || v[0] < 128 { return Err(Data); }
        }
        if v.len() > 32 { return Err(Data); }
        half[32 - v.len()..].copy_from_slice(v);
    }
    if !input.is_empty() { return Err(Data); }
    Ok(out)
}

fn check_signature(key: &StoredCryptoKey, sig: &[u8], data: &[u8], client_data: &[u8]) -> Result<()> {
    let mut message = data.to_vec();
    message.extend(sha256(client_data));
    let ok = crypto::verify(key, &crypto::SignParams::Ecdsa(HashAlg::Sha256), &raw_signature(sig)?, &message).map_err(|_| Data)?;
    if !ok { return Err(Security); }
    Ok(())
}

fn check_packed(key: &StoredCryptoKey, stmt: &Value<'_>, data: &[u8], client: &[u8]) -> Result<()> {
    if stmt.get(Text("alg"))? != &Int(-7) || stmt.entries()?.len() != 2 { return Err(Data); }
    check_signature(key, stmt.get(Text("sig"))?.bytes()?, data, client)
}

/// Relying-party state. Each ceremony takes the independently expected
/// origin, challenge, RP ID, embedding context and verification requirement.
pub struct RegisteredCredential {
    id: Vec<u8>,
    rp_id: String,
    user_id: Vec<u8>,
    public: StoredCryptoKey,
    count: u32,
}

impl RegisteredCredential {
    pub fn register(expected: &Request, credential: &Credential) -> Result<Self> {
        let Operation::Create { user_id, exclude, .. } = &expected.operation else { return Err(Data) };
        let Response::Attestation { object, auth_data, .. } = &credential.response else { return Err(Data) };
        check_client(expected, &credential.client_data)?;
        let att = decode(object)?;
        if auth_data != att.get(Text("authData"))?.bytes()? { return Err(Data); }
        let (id, public, count) = registration(expected, auth_data)?;
        if id != credential.id || exclude.contains(&id) { return Err(Security); }
        let stmt = att.get(Text("attStmt"))?;
        match att.get(Text("fmt"))?.text()? {
            "none" if stmt.entries()?.is_empty() => (),
            "packed" => check_packed(&public, stmt, auth_data, &credential.client_data)?,
            _ => return Err(NotSupported),
        }
        Ok(Self { id, rp_id: expected.rp_id.clone(), user_id: user_id.clone(), public, count })
    }

    pub fn verify(&mut self, expected: &Request, credential: &Credential) -> Result<()> {
        let Operation::Get { allow } = &expected.operation else { return Err(Data) };
        let Response::Assertion { auth_data, signature, user_handle } = &credential.response else { return Err(Data) };
        check_client(expected, &credential.client_data)?;
        if self.rp_id != expected.rp_id || self.id != credential.id
            || (!allow.is_empty() && !allow.contains(&self.id)) || user_handle.as_ref().map_or(allow.is_empty(), |u| u != &self.user_id)
        {
            return Err(Security);
        }
        let count = header(expected, auth_data, false)?;
        check_signature(&self.public, signature, auth_data, &credential.client_data)?;
        if (count != 0 || self.count != 0) && count <= self.count { return Err(Error::InvalidState); }
        self.count = count;
        Ok(())
    }

    pub fn sign_count(&self) -> u32 { self.count }
}
