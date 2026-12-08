//! Realm-owned CryptoKey handles and Promise capabilities. Only owned Rust inputs
//! cross the worker boundary. Navigation discards the old realm's queued operations.
use crate::fetch_js::Capability;
use crate::js_host::{accessor, arg, field, internal, method, own, prop, with_host, WebHost};
use crate::session::{Events, PageSession};
use crate::web_apis::for_each_iterable;
use crate::WakeFn;
use crypto::{
    AesMode, CryptoError, DeriveParams, EcAlgKind, EncryptParams, ExportData, GeneratedKey, HashAlg, ImportData,
    JsonWebKey, KeyAlgorithm, KeyFormat, KeyType, KeyUsages, NamedCurve, RsaAlgKind, SignParams, StoredCryptoKey,
};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{Atom, GcTracer, HostClassId, JsContext, JsException, JsValue, ObjId, ObjectKind, PropFlags};
use makepad_web_crypto as crypto;
use std::collections::{HashMap, VecDeque};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::time::Duration;

const KEY_LIMIT: usize = 4096;
const USAGES: [&str; 8] = ["encrypt", "decrypt", "sign", "verify", "deriveKey", "deriveBits", "wrapKey", "unwrapKey"];
type Job = Box<dyn FnOnce() -> crypto::Result<Output> + Send>;
type Work = (u64, Job);
enum Output {
    Bytes(Vec<u8>),
    Bool(bool),
    Key(StoredCryptoKey),
    Generated(GeneratedKey),
    Export(ExportData),
}
struct Reply {
    worker: usize,
    id: u64,
    value: crypto::Result<Output>,
}
struct Worker {
    tx: mpsc::SyncSender<Work>,
    busy: bool,
}
struct Pool {
    workers: Vec<Worker>,
    tx: mpsc::Sender<Reply>,
    rx: mpsc::Receiver<Reply>,
    ready: Arc<AtomicBool>,
    wake: Option<WakeFn>,
    waiting: VecDeque<Work>,
}
impl Pool {
    fn new(wake: Option<WakeFn>) -> Self {
        let (tx, rx) = mpsc::channel();
        Self { workers: vec![], tx, rx, wake, ready: Arc::default(), waiting: VecDeque::new() }
    }
    fn spawn(&mut self) -> std::io::Result<()> {
        let worker = self.workers.len();
        let (tx, rx) = mpsc::sync_channel::<Work>(1);
        let done = self.tx.clone();
        let ready = self.ready.clone();
        let wake = self.wake.clone();
        std::thread::Builder::new().name("web-crypto".into()).spawn(move || {
            while let Ok((id, job)) = rx.recv() {
                let value = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job))
                    .unwrap_or(Err(CryptoError::OperationError("Crypto worker stopped")));
                if done.send(Reply { worker, id, value }).is_err() {
                    break;
                }
                ready.store(true, Ordering::Release);
                if let Some(wake) = &wake {
                    wake()
                }
            }
        })?;
        self.workers.push(Worker { tx, busy: false });
        Ok(())
    }
    fn submit(&mut self, id: u64, job: Job) -> crypto::Result<()> {
        if self.workers.iter().all(|w| w.busy) && self.workers.len() < 2 {
            if self.spawn().is_err() && self.workers.is_empty() {
                return Err(CryptoError::OperationError("Unable to start crypto worker"));
            }
        }
        self.waiting.push_back((id, job));
        self.dispatch();
        Ok(())
    }
    fn dispatch(&mut self) {
        for (index, w) in self.workers.iter_mut().enumerate().filter(|(_, w)| !w.busy) {
            let Some(task) = self.waiting.pop_front() else { break };
            match w.tx.try_send(task) {
                Ok(()) => w.busy = true,
                Err(mpsc::TrySendError::Full(task)) => self.waiting.push_front(task),
                Err(mpsc::TrySendError::Disconnected((id, _))) => {
                    let value = Err(CryptoError::OperationError("Crypto worker stopped"));
                    let _ = self.tx.send(Reply { worker: index, id, value });
                    self.ready.store(true, Ordering::Release);
                }
            }
        }
    }
    fn drain(&mut self) -> Vec<Reply> {
        self.ready.store(false, Ordering::Release);
        let replies: Vec<_> = self.rx.try_iter().collect();
        for r in &replies {
            self.workers[r.worker].busy = false
        }
        self.dispatch();
        replies
    }
}
#[derive(Default)]
pub(crate) struct CryptoState {
    singletons: Option<(ObjId, ObjId)>,
    engine: crypto::SubtleEngine,
    key_class: Option<HostClassId>,
    subtle_class: Option<HostClassId>,
    keys: HashMap<u64, Arc<StoredCryptoKey>>,
    caps: HashMap<u64, Capability>,
    pool: Option<Pool>,
}
impl CryptoState {
    pub(crate) fn owns_class(&self, c: HostClassId) -> bool {
        Some(c) == self.key_class || Some(c) == self.subtle_class
    }
    pub(crate) fn mark_roots(&self, tr: &mut GcTracer) {
        if let Some((crypto, subtle)) = self.singletons {
            tr.mark_obj(crypto);
            tr.mark_obj(subtle)
        }
        for cap in self.caps.values() {
            cap.trace(tr)
        }
    }
    pub(crate) fn finalize_object(&mut self, c: HostClassId, id: u64) {
        if Some(c) == self.key_class {
            self.keys.remove(&id);
        }
    }
    pub(crate) fn shutdown(&mut self) {
        self.engine.cancel();
        self.pool.take();
        self.caps.clear();
        self.keys.clear()
    }
    pub(crate) fn ready(&self) -> bool {
        self.pool.as_ref().is_some_and(|p| p.ready.load(Ordering::Acquire))
    }
    pub(crate) fn wakeup(&self) -> Option<Duration> {
        if self.ready() {
            Some(Duration::ZERO)
        } else if !self.caps.is_empty() && self.pool.as_ref()?.wake.is_none() {
            Some(Duration::from_millis(16))
        } else {
            None
        }
    }
}
fn interface(vm: &mut Vm, h: &mut WebHost, name: &'static str) -> ObjId {
    let proto = vm.new_object();
    let ctor = vm.new_native_fn(name, 0, |cx, _, _| Err(cx.vm.type_error("Illegal constructor")), true);
    vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
    vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    let tag = vm.new_string(name);
    vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));
    let atom = vm.atoms.intern(name);
    vm.define_value(vm.global, atom, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    h.protos.insert(name, proto);
    proto
}
pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let Some(obj) = own(vm, vm.global, "crypto").as_obj() else { return };
    let proto = interface(vm, h, "Crypto");
    vm.set_object_proto(obj, Some(proto));
    for name in ["getRandomValues", "randomUUID"] {
        let atom = vm.atoms.intern(name);
        let v = own(vm, obj, name);
        vm.delete_own(obj, atom);
        vm.define_value(proto, atom, v, PropFlags::HIDDEN);
    }
    if !(makepad_web_net::is_potentially_trustworthy(&h.page.url) || h.page.is_file) {
        return;
    }
    let s = interface(vm, h, "SubtleCrypto");
    let k = interface(vm, h, "CryptoKey");
    let sc = WebHost::register_dynamic_class(vm, "SubtleCrypto");
    let kc = WebHost::register_dynamic_class(vm, "CryptoKey");
    h.sub.crypto.key_class = Some(kc);
    h.sub.crypto.subtle_class = Some(sc);
    let wrapper = vm.alloc_object(Some(s), ObjectKind::Host { class_id: sc, data_id: 0, internal: vec![] });
    h.sub.crypto.singletons = Some((obj, wrapper));
    accessor(
        vm,
        proto,
        "subtle",
        Some(|cx, t, _| {
            with_host(cx, |vm, h| {
                let (receiver, subtle) = h.sub.crypto.singletons.unwrap();
                if t.as_obj() == Some(receiver) {
                    Ok(JsValue::from_obj(subtle))
                } else {
                    Err(vm.type_error("Expected Crypto"))
                }
            })
        }),
        None,
    );
    macro_rules! method_for {
        ($name:literal, $len:literal, $op:ident) => {
            method(vm, s, $name, $len, |cx, receiver, args| invoke(cx, receiver, args, Op::$op))
        };
    }
    method_for!("digest", 2, Digest);
    method_for!("generateKey", 3, Generate);
    method_for!("importKey", 5, Import);
    method_for!("exportKey", 2, Export);
    method_for!("encrypt", 3, Encrypt);
    method_for!("decrypt", 3, Decrypt);
    method_for!("sign", 3, Sign);
    method_for!("verify", 4, Verify);
    method_for!("deriveBits", 2, DeriveBits);
    method_for!("deriveKey", 5, DeriveKey);
    method_for!("wrapKey", 4, Wrap);
    method_for!("unwrapKey", 7, Unwrap);
    accessor(vm, k, "type", Some(key_slot::<0>), None);
    accessor(vm, k, "extractable", Some(key_slot::<1>), None);
    accessor(vm, k, "algorithm", Some(key_slot::<2>), None);
    accessor(vm, k, "usages", Some(key_slot::<3>), None);
}
fn branded(vm: &Vm, v: JsValue, class: Option<HostClassId>) -> Option<u64> {
    match vm.heap.obj(v.as_obj()?).kind {
        ObjectKind::Host { class_id, data_id, .. } if class == Some(class_id) => Some(data_id),
        _ => None,
    }
}
fn key_slot<const I: usize>(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        branded(vm, t, h.sub.crypto.key_class)
            .map(|_| internal(vm, t, I))
            .ok_or_else(|| vm.type_error("Expected CryptoKey"))
    })
}
fn key(cx: &mut JsContext, v: JsValue) -> JsResult<Arc<StoredCryptoKey>> {
    with_host(cx, |vm, h| {
        branded(vm, v, h.sub.crypto.key_class)
            .and_then(|id| h.sub.crypto.keys.get(&id).cloned())
            .ok_or_else(|| vm.type_error("Expected CryptoKey"))
    })
}
fn error(vm: &mut Vm, h: &WebHost, e: CryptoError) -> JsException {
    let (name, msg) = match e {
        CryptoError::NotSupported(m) => ("NotSupportedError", m),
        CryptoError::InvalidAccess(m) => ("InvalidAccessError", m),
        CryptoError::DataError(m) => ("DataError", m),
        CryptoError::OperationError(m) => ("OperationError", m),
        CryptoError::SyntaxError(m) => ("SyntaxError", m),
        CryptoError::TypeError(m) => return vm.type_error(m),
    };
    h.dom_exception(vm, name, msg)
}
fn failed<T>(cx: &mut JsContext, e: CryptoError) -> JsResult<T> {
    with_host(cx, |vm, h| Err(error(vm, h, e)))
}
fn unsupported<T>(cx: &mut JsContext) -> JsResult<T> {
    failed(cx, CryptoError::NotSupported("Unsupported algorithm or operation"))
}
fn bytes(cx: &mut JsContext, v: JsValue) -> JsResult<Vec<u8>> {
    match cx.vm.as_bytes_view(v) {
        Some(b) if b.len() <= crypto::MAX_BYTES => Ok(b.to_vec()),
        Some(_) => failed(cx, CryptoError::OperationError("Buffer exceeds 64 MiB")),
        None => Err(cx.vm.type_error("Expected an attached BufferSource")),
    }
}
fn member_bytes(cx: &mut JsContext, dict: JsValue, name: &str, optional: bool) -> JsResult<Vec<u8>> {
    let v = prop(cx, dict, name)?;
    if optional && v.is_undefined() {
        return Ok(vec![]);
    }
    bytes(cx, v)
}
fn number(cx: &mut JsContext, v: JsValue, max: u64) -> JsResult<u64> {
    let n = cx.to_number(v)?.trunc();
    if !n.is_finite() || n < 0. || n > max as f64 {
        return Err(cx.vm.type_error("Integer outside Web IDL range"));
    }
    Ok(n as u64)
}
fn integer(cx: &mut JsContext, v: JsValue, name: &str, max: u64, default: Option<u64>) -> JsResult<u64> {
    let v = prop(cx, v, name)?;
    if v.is_undefined() {
        if let Some(n) = default {
            return Ok(n);
        }
    }
    number(cx, v, max)
}
fn name(cx: &mut JsContext, v: JsValue) -> JsResult<String> {
    let v = if v.is_object() { prop(cx, v, "name")? } else { v };
    if v.is_undefined() {
        return Err(cx.vm.type_error("Missing algorithm name"));
    }
    Ok(cx.to_string(v)?.to_ascii_uppercase())
}
fn hash(cx: &mut JsContext, v: JsValue) -> JsResult<HashAlg> {
    match name(cx, v)?.as_str() {
        "SHA-1" => Ok(HashAlg::Sha1),
        "SHA-256" => Ok(HashAlg::Sha256),
        "SHA-384" => Ok(HashAlg::Sha384),
        "SHA-512" => Ok(HashAlg::Sha512),
        _ => unsupported(cx),
    }
}
fn hash_field(cx: &mut JsContext, v: JsValue) -> JsResult<HashAlg> {
    let h = prop(cx, v, "hash")?;
    hash(cx, h)
}
fn format(cx: &mut JsContext, v: JsValue) -> JsResult<KeyFormat> {
    match cx.to_string(v)?.as_ref() {
        "raw" => Ok(KeyFormat::Raw),
        "jwk" => Ok(KeyFormat::Jwk),
        "spki" => Ok(KeyFormat::Spki),
        "pkcs8" => Ok(KeyFormat::Pkcs8),
        _ => Err(cx.vm.type_error("Unknown key format")),
    }
}
fn usages(cx: &mut JsContext, v: JsValue, unique: bool) -> JsResult<KeyUsages> {
    if !v.is_object() {
        return Err(cx.vm.type_error("Expected a sequence of key usages"));
    }
    let mut mask = 0;
    for_each_iterable(cx, v, |cx, v| {
        let s = cx.to_string(v)?;
        let Some(i) = USAGES.iter().position(|u| *u == s.as_ref()) else {
            return Err(cx.vm.type_error("Unknown key usage"));
        };
        if unique && mask & (1 << i) != 0 {
            return failed(cx, CryptoError::DataError("Duplicate JWK key_ops"));
        }
        mask |= 1 << i;
        Ok(())
    })?;
    Ok(KeyUsages(mask))
}
fn key_alg(cx: &mut JsContext, v: JsValue, generate: bool) -> JsResult<KeyAlgorithm> {
    let n = name(cx, v)?;
    Ok(match n.as_str() {
        "AES-GCM" | "AES-CBC" | "AES-CTR" | "AES-KW" => {
            let mode = match n.as_str() {
                "AES-GCM" => AesMode::Gcm,
                "AES-CBC" => AesMode::Cbc,
                "AES-CTR" => AesMode::Ctr,
                _ => AesMode::Kw,
            };
            KeyAlgorithm::Aes {
                mode,
                length_bits: if generate { integer(cx, v, "length", 65535, None)? as u16 } else { 0 },
            }
        }
        "HKDF" => KeyAlgorithm::Hkdf,
        "PBKDF2" => KeyAlgorithm::Pbkdf2,
        "HMAC" => {
            let hash = hash_field(cx, v)?;
            let length = prop(cx, v, "length")?;
            let length_bits = if length.is_undefined() {
                0
            } else {
                let bits = number(cx, length, u32::MAX.into())?;
                if bits == 0 {
                    return failed(
                        cx,
                        if generate {
                            CryptoError::OperationError("Zero HMAC length")
                        } else {
                            CryptoError::DataError("Zero HMAC length")
                        },
                    );
                }
                bits as usize
            };
            KeyAlgorithm::Hmac { hash, length_bits }
        }
        "ECDH" | "ECDSA" => {
            let c = prop(cx, v, "namedCurve")?;
            let curve = match cx.to_string(c)?.as_ref() {
                "P-256" => NamedCurve::P256,
                "P-384" => NamedCurve::P384,
                _ => return unsupported(cx),
            };
            KeyAlgorithm::Ec { kind: if n == "ECDH" { EcAlgKind::Ecdh } else { EcAlgKind::Ecdsa }, curve }
        }
        "RSA-OAEP" | "RSA-PSS" | "RSASSA-PKCS1-V1_5" => {
            let kind = match n.as_str() {
                "RSA-OAEP" => RsaAlgKind::Oaep,
                "RSA-PSS" => RsaAlgKind::Pss,
                _ => RsaAlgKind::Pkcs1,
            };
            let hash = hash_field(cx, v)?;
            let (modulus_length, public_exponent) = if generate {
                let length = integer(cx, v, "modulusLength", u32::MAX.into(), None)?;
                if !(1024..=4096).contains(&length) {
                    return failed(cx, CryptoError::OperationError("Invalid RSA modulus length"));
                }
                let e = prop(cx, v, "publicExponent")?;
                if !e.as_obj().is_some_and(|o| {
                    matches!(
                        cx.vm.heap.obj(o).kind,
                        ObjectKind::TypedArray { kind: makepad_js::object::TypedArrayKind::Uint8, .. }
                    )
                }) {
                    return Err(cx.vm.type_error("publicExponent must be a Uint8Array"));
                }
                (length as u16, bytes(cx, e)?)
            } else {
                (0, vec![])
            };
            KeyAlgorithm::Rsa { kind, hash, modulus_length, public_exponent }
        }
        _ => return unsupported(cx),
    })
}
fn encryption(cx: &mut JsContext, v: JsValue, wrapping: bool) -> JsResult<EncryptParams> {
    Ok(match name(cx, v)?.as_str() {
        "AES-GCM" => EncryptParams::Gcm {
            iv: member_bytes(cx, v, "iv", false)?,
            aad: member_bytes(cx, v, "additionalData", true)?,
            tag_bits: integer(cx, v, "tagLength", 255, Some(128))? as u8,
        },
        "AES-CBC" => EncryptParams::Cbc { iv: member_bytes(cx, v, "iv", false)? },
        "AES-CTR" => EncryptParams::Ctr {
            counter: member_bytes(cx, v, "counter", false)?,
            length: integer(cx, v, "length", 255, None)? as u8,
        },
        "AES-KW" if wrapping => EncryptParams::Kw,
        "RSA-OAEP" => EncryptParams::Oaep { label: member_bytes(cx, v, "label", true)? },
        _ => return unsupported(cx),
    })
}
fn signature(cx: &mut JsContext, v: JsValue) -> JsResult<SignParams> {
    Ok(match name(cx, v)?.as_str() {
        "HMAC" => SignParams::Hmac,
        "ECDSA" => SignParams::Ecdsa(hash_field(cx, v)?),
        "RSASSA-PKCS1-V1_5" => SignParams::Pkcs1,
        "RSA-PSS" => SignParams::Pss { salt_length: integer(cx, v, "saltLength", u32::MAX.into(), None)? as usize },
        _ => return unsupported(cx),
    })
}
fn jwk_input(cx: &mut JsContext, v: JsValue) -> JsResult<JsonWebKey> {
    if !v.is_object() {
        return Err(cx.vm.type_error("Expected a JsonWebKey dictionary"));
    }
    let mut j = JsonWebKey::default();
    for field in ["kty", "alg", "use", "crv", "x", "y", "k", "d", "n", "e", "p", "q", "dp", "dq", "qi"] {
        let value = prop(cx, v, field)?;
        if !value.is_undefined() {
            j.fields.insert(field.to_string(), cx.to_string(value)?.to_string());
        }
    }
    let ext = prop(cx, v, "ext")?;
    if !ext.is_undefined() {
        j.ext = Some(cx.vm.truthy(ext))
    }
    let ops = prop(cx, v, "key_ops")?;
    if !ops.is_undefined() {
        j.key_ops = Some(usages(cx, ops, true)?)
    }
    if !prop(cx, v, "oth")?.is_undefined() {
        return unsupported(cx);
    }
    Ok(j)
}
fn strings(vm: &mut Vm, mask: KeyUsages) -> JsValue {
    let values =
        USAGES.iter().enumerate().filter(|(i, _)| mask.0 & (1 << i) != 0).map(|(_, s)| vm.new_string(s)).collect();
    JsValue::from_obj(vm.new_array(values))
}
fn jwk_output(vm: &mut Vm, j: JsonWebKey) -> JsValue {
    let obj = vm.new_object();
    for (k, v) in j.fields {
        let s = vm.new_string(&v);
        field(vm, obj, &k, s)
    }
    if let Some(ext) = j.ext {
        field(vm, obj, "ext", JsValue::from_bool(ext))
    }
    if let Some(ops) = j.key_ops {
        let seq = strings(vm, ops);
        field(vm, obj, "key_ops", seq)
    }
    JsValue::from_obj(obj)
}
/// A short-lived worker realm supplies the VM's JSON codec. It has pristine
/// intrinsics and no document, so page accessors never see unwrapped key material.
fn key_json<T>(method: &str, f: impl FnOnce(&mut JsContext, JsValue) -> JsResult<T>) -> crypto::Result<T> {
    let mut js = makepad_js::JsRuntime::new();
    js.with_context(None, |cx| {
        let json = own(cx.vm, cx.vm.global, "JSON").as_obj().unwrap();
        let method = own(cx.vm, json, method);
        f(cx, method)
    })
    .map_err(|_| CryptoError::DataError("Invalid wrapped JWK"))
}
fn alg_object(vm: &mut Vm, alg: &KeyAlgorithm) -> JsValue {
    let obj = vm.new_object();
    let set_hash = |vm: &mut Vm, h: HashAlg| {
        let sub = vm.new_object();
        let value = vm.new_string(match h {
            HashAlg::Sha1 => "SHA-1",
            HashAlg::Sha256 => "SHA-256",
            HashAlg::Sha384 => "SHA-384",
            HashAlg::Sha512 => "SHA-512",
        });
        field(vm, sub, "name", value);
        field(vm, obj, "hash", JsValue::from_obj(sub))
    };
    let name = match alg {
        KeyAlgorithm::Aes { mode, length_bits } => {
            field(vm, obj, "length", JsValue::number((*length_bits).into()));
            match mode {
                AesMode::Cbc => "AES-CBC",
                AesMode::Ctr => "AES-CTR",
                AesMode::Gcm => "AES-GCM",
                AesMode::Kw => "AES-KW",
            }
        }
        KeyAlgorithm::Hmac { hash, length_bits } => {
            set_hash(vm, *hash);
            field(vm, obj, "length", JsValue::number(*length_bits as f64));
            "HMAC"
        }
        KeyAlgorithm::Ec { kind, curve } => {
            let v = vm.new_string(match curve {
                NamedCurve::P256 => "P-256",
                NamedCurve::P384 => "P-384",
            });
            field(vm, obj, "namedCurve", v);
            match kind {
                EcAlgKind::Ecdsa => "ECDSA",
                EcAlgKind::Ecdh => "ECDH",
            }
        }
        KeyAlgorithm::Rsa { kind, hash, modulus_length, public_exponent } => {
            set_hash(vm, *hash);
            field(vm, obj, "modulusLength", JsValue::number((*modulus_length).into()));
            let e = vm.new_uint8_array(public_exponent.clone());
            field(vm, obj, "publicExponent", JsValue::from_obj(e));
            match kind {
                RsaAlgKind::Pss => "RSA-PSS",
                RsaAlgKind::Oaep => "RSA-OAEP",
                RsaAlgKind::Pkcs1 => "RSASSA-PKCS1-v1_5",
            }
        }
        KeyAlgorithm::Hkdf => "HKDF",
        KeyAlgorithm::Pbkdf2 => "PBKDF2",
    };
    let name = vm.new_string(name);
    field(vm, obj, "name", name);
    JsValue::from_obj(obj)
}
fn store(vm: &mut Vm, h: &mut WebHost, k: StoredCryptoKey) -> JsResult<JsValue> {
    if h.sub.crypto.keys.len() >= KEY_LIMIT {
        return Err(h.dom_exception(vm, "QuotaExceededError", "Too many live CryptoKeys"));
    }
    let ty = vm.new_string(match k.key_type {
        KeyType::Private => "private",
        KeyType::Public => "public",
        KeyType::Secret => "secret",
    });
    let internal = vec![ty, JsValue::from_bool(k.extractable), alg_object(vm, &k.algorithm), strings(vm, k.usages)];
    let id = h.fresh_id();
    h.sub.crypto.keys.insert(id, Arc::new(k));
    Ok(JsValue::from_obj(vm.alloc_object(
        Some(h.protos["CryptoKey"]),
        ObjectKind::Host { class_id: h.sub.crypto.key_class.unwrap(), data_id: id, internal },
    )))
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Op {
    Digest,
    Generate,
    Import,
    Export,
    Encrypt,
    Decrypt,
    Sign,
    Verify,
    DeriveBits,
    DeriveKey,
    Wrap,
    Unwrap,
}
fn job(cx: &mut JsContext, op: Op, a: &[JsValue]) -> JsResult<Job> {
    let (rng, engine) = with_host(cx, |_, h| Ok((h.config.random_bytes, h.sub.crypto.engine.clone())))?;
    let v = |i| arg(a, i);
    let task: Job = match op {
        Op::Digest => {
            let alg = hash(cx, v(0))?;
            let data = bytes(cx, v(1))?;
            Box::new(move || Ok(Output::Bytes(crypto::digest(alg, &data))))
        }
        Op::Generate => {
            let alg = key_alg(cx, v(0), true)?;
            let ext = cx.vm.truthy(v(1));
            let u = usages(cx, v(2), false)?;
            if matches!(alg, KeyAlgorithm::Hkdf | KeyAlgorithm::Pbkdf2) {
                return unsupported(cx);
            }
            Box::new(move || engine.generate_key(&alg, ext, u, rng).map(Output::Generated))
        }
        Op::Import => {
            let f = format(cx, v(0))?;
            let data = if f == KeyFormat::Jwk {
                ImportData::Jwk(jwk_input(cx, v(1))?)
            } else {
                ImportData::Bytes(bytes(cx, v(1))?)
            };
            let alg = key_alg(cx, v(2), false)?;
            let ext = cx.vm.truthy(v(3));
            let u = usages(cx, v(4), false)?;
            Box::new(move || crypto::import_key(f, &data, &alg, ext, u).map(Output::Key))
        }
        Op::Export => {
            let f = format(cx, v(0))?;
            let k = key(cx, v(1))?;
            Box::new(move || crypto::export_key(f, &k).map(Output::Export))
        }
        Op::Encrypt | Op::Decrypt => {
            let params = encryption(cx, v(0), false)?;
            let k = key(cx, v(1))?;
            let data = bytes(cx, v(2))?;
            Box::new(move || {
                if op == Op::Encrypt {
                    crypto::encrypt(&k, &params, &data, rng)
                } else {
                    crypto::decrypt(&k, &params, &data, rng)
                }
                .map(Output::Bytes)
            })
        }
        Op::Sign | Op::Verify => {
            let params = signature(cx, v(0))?;
            let k = key(cx, v(1))?;
            let first = bytes(cx, v(2))?;
            if op == Op::Sign {
                Box::new(move || crypto::sign(&k, &params, &first, rng).map(Output::Bytes))
            } else {
                let data = bytes(cx, v(3))?;
                Box::new(move || crypto::verify(&k, &params, &first, &data).map(Output::Bool))
            }
        }
        Op::DeriveBits | Op::DeriveKey => {
            let alg = name(cx, v(0))?;
            let base = key(cx, v(1))?;
            let peer;
            let params = match alg.as_str() {
                "ECDH" => {
                    let p = prop(cx, v(0), "public")?;
                    peer = Some(key(cx, p)?);
                    None
                }
                "HKDF" => {
                    peer = None;
                    Some(DeriveParams::Hkdf {
                        hash: hash_field(cx, v(0))?,
                        salt: member_bytes(cx, v(0), "salt", false)?,
                        info: member_bytes(cx, v(0), "info", false)?,
                    })
                }
                "PBKDF2" => {
                    peer = None;
                    Some(DeriveParams::Pbkdf2 {
                        hash: hash_field(cx, v(0))?,
                        salt: member_bytes(cx, v(0), "salt", false)?,
                        iterations: integer(cx, v(0), "iterations", u32::MAX.into(), None)? as u32,
                    })
                }
                _ => return unsupported(cx),
            };
            let target = if op == Op::DeriveKey {
                Some((key_alg(cx, v(2), true)?, cx.vm.truthy(v(3)), usages(cx, v(4), false)?))
            } else {
                None
            };
            let length = if op == Op::DeriveBits && !v(2).is_nullish() {
                Some(number(cx, v(2), u32::MAX.into())? as usize)
            } else {
                None
            };
            Box::new(move || {
                let p = match &peer {
                    Some(k) => DeriveParams::Ecdh(k),
                    None => params.unwrap(),
                };
                if let Some((alg, ext, u)) = target {
                    engine.derive_key(&base, &p, &alg, ext, u).map(Output::Key)
                } else {
                    engine.derive_bits(&base, &p, length).map(Output::Bytes)
                }
            })
        }
        Op::Wrap => {
            let f = format(cx, v(0))?;
            let to_wrap = key(cx, v(1))?;
            let k = key(cx, v(2))?;
            let p = encryption(cx, v(3), true)?;
            Box::new(move || {
                let mut data = match crypto::export_key(f, &to_wrap)? {
                    ExportData::Bytes(b) => b,
                    ExportData::Jwk(j) => key_json("stringify", |cx, stringify| {
                        let obj = jwk_output(cx.vm, j);
                        let v = cx.call(stringify, JsValue::UNDEFINED, &[obj])?;
                        Ok(cx.to_string(v)?.as_bytes().to_vec())
                    })?,
                };
                if f == KeyFormat::Jwk && matches!(p, EncryptParams::Kw) {
                    data.resize(data.len().next_multiple_of(8), b' ')
                }
                crypto::wrap_bytes(&k, &p, &data, rng).map(Output::Bytes)
            })
        }
        Op::Unwrap => {
            let f = format(cx, v(0))?;
            let data = bytes(cx, v(1))?;
            let k = key(cx, v(2))?;
            let p = encryption(cx, v(3), true)?;
            let alg = key_alg(cx, v(4), false)?;
            let ext = cx.vm.truthy(v(5));
            let u = usages(cx, v(6), false)?;
            Box::new(move || {
                let bytes = crypto::unwrap_bytes(&k, &p, &data, rng)?;
                let data = if f == KeyFormat::Jwk {
                    let text =
                        std::str::from_utf8(&bytes).map_err(|_| CryptoError::DataError("Invalid wrapped JWK"))?;
                    ImportData::Jwk(key_json("parse", |cx, parse| {
                        let text = cx.vm.new_string(text);
                        let v = cx.call(parse, JsValue::UNDEFINED, &[text])?;
                        cx.root(v);
                        jwk_input(cx, v)
                    })?)
                } else {
                    ImportData::Bytes(bytes)
                };
                crypto::import_key(f, &data, &alg, ext, u).map(Output::Key)
            })
        }
    };
    Ok(task)
}
fn invoke(cx: &mut JsContext, t: JsValue, a: &[JsValue], op: Op) -> JsResult<JsValue> {
    let cap = Capability::new(cx)?;
    cap.root(cx);
    let result = (|| {
        with_host(cx, |vm, h| {
            branded(vm, t, h.sub.crypto.subtle_class).ok_or_else(|| vm.type_error("Expected SubtleCrypto"))
        })?;
        let task = job(cx, op, a)?;
        with_host(cx, |vm, h| {
            let id = h.fresh_id();
            let pool = h.sub.crypto.pool.get_or_insert_with(|| Pool::new(h.config.wake.clone()));
            pool.submit(id, task).map_err(|e| error(vm, h, e))?;
            h.sub.crypto.caps.insert(id, cap);
            Ok(())
        })
    })();
    match result {
        Ok(()) => Ok(JsValue::from_obj(cap.promise())),
        Err(e) => cap.settle(cx, Err(e)),
    }
}
fn output(cx: &mut JsContext, out: Output) -> JsResult<JsValue> {
    with_host(cx, |vm, h| match out {
        Output::Bytes(b) | Output::Export(ExportData::Bytes(b)) => {
            vm.check_alloc(b.len())?;
            Ok(JsValue::from_obj(vm.new_array_buffer(b)))
        }
        Output::Bool(b) => Ok(JsValue::from_bool(b)),
        Output::Export(ExportData::Jwk(j)) => Ok(jwk_output(vm, j)),
        Output::Key(k) | Output::Generated(GeneratedKey::Secret(k)) => store(vm, h, k),
        Output::Generated(GeneratedKey::Pair { public, private }) => {
            if h.sub.crypto.keys.len() + 2 > KEY_LIMIT {
                return Err(h.dom_exception(vm, "QuotaExceededError", "Too many live CryptoKeys"));
            }
            let o = vm.new_object();
            let p = store(vm, h, public)?;
            field(vm, o, "publicKey", p);
            let k = store(vm, h, private)?;
            field(vm, o, "privateKey", k);
            Ok(JsValue::from_obj(o))
        }
    })
}
impl PageSession {
    pub(crate) fn step_crypto(&mut self, events: &mut Events) {
        if !self.host.sub.crypto.ready() {
            return;
        }
        let replies = self.host.sub.crypto.pool.as_mut().unwrap().drain();
        let document = self.document;
        for reply in replies {
            if self.document != document {
                break;
            }
            let Some(cap) = self.host.sub.crypto.caps.remove(&reply.id) else { continue };
            self.set_fuel(self.config.turn_ops_budget);
            let Some(js) = &mut self.js else { return };
            let result = js.with_context(Some(&mut self.host), |cx| {
                let mark = cx.root_mark();
                cap.root(cx);
                let value = match reply.value {
                    Ok(out) => output(cx, out),
                    Err(e) => failed(cx, e),
                };
                let settled = cap.settle(cx, value);
                cx.root_reset(mark);
                settled
            });
            self.record_ops();
            if let Err(e) = result {
                self.report_error(e)
            }
            self.microtasks(events);
            self.after_turn(events);
        }
    }
}
