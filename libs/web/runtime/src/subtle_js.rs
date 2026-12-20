//! Realm-owned CryptoKey handles and Promise capabilities. Only owned Rust inputs
//! cross the worker boundary. Navigation discards the old realm's queued operations.
#![forbid(unsafe_code)]
use crate::fetch_js::Capability;
use crate::js_host::{accessor, arg, field, internal, method, own, prop, host_parts, with_host, WebHost};
use crate::session::{Events, PageSession};
use crate::web_apis::for_each_iterable;
use crate::WakeFn;
use crypto::{
    AesMode, Argon2Params, Argon2Variant, CryptoError, DeriveParams, DigestAlg, EcAlgKind, EncryptParams, ExportData,
    GeneratedKey, HashAlg, ImportData, JsonWebKey, KeyAlgorithm, KeyFormat, KeyType, KeyUsages, NamedCurve, OkpCurve,
    PqKind, RsaAlgKind, SignParams, StoredCryptoKey,
};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, HostClassId, JsContext, JsException, JsValue, ObjId, PropFlags};
use makepad_web_crypto as crypto;
use std::collections::{HashMap, VecDeque};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::time::Duration;

/// `KeyUsage`, in the bit order of [`KeyUsages`].
const USAGES: [&str; 12] = [
    "encrypt",
    "decrypt",
    "sign",
    "verify",
    "deriveKey",
    "deriveBits",
    "wrapKey",
    "unwrapKey",
    "encapsulateKey",
    "encapsulateBits",
    "decapsulateKey",
    "decapsulateBits",
];
/// The registered algorithm names, which match case-insensitively.
const NAMES: [&str; 43] = [
    "RSASSA-PKCS1-v1_5",
    "RSA-PSS",
    "RSA-OAEP",
    "ECDSA",
    "ECDH",
    "Ed25519",
    "Ed448",
    "X25519",
    "X448",
    "AES-CTR",
    "AES-CBC",
    "AES-GCM",
    "AES-KW",
    "AES-OCB",
    "ChaCha20-Poly1305",
    "HMAC",
    "KMAC128",
    "KMAC256",
    "HKDF",
    "PBKDF2",
    "Argon2d",
    "Argon2i",
    "Argon2id",
    "SHA-1",
    "SHA-256",
    "SHA-384",
    "SHA-512",
    "SHA3-256",
    "SHA3-384",
    "SHA3-512",
    "cSHAKE128",
    "cSHAKE256",
    "TurboSHAKE128",
    "TurboSHAKE256",
    "KT128",
    "KT256",
    "ML-DSA-44",
    "ML-DSA-65",
    "ML-DSA-87",
    "ML-KEM-512",
    "ML-KEM-768",
    "ML-KEM-1024",
    "MLKEM768-P256",
];
const HYBRID_NAMES: [&str; 2] = ["MLKEM768-X25519", "MLKEM1024-P384"];
type Job = Box<dyn FnOnce() -> crypto::Result<Output> + Send>;
type Work = (u64, Job);
enum Output {
    WebAuthn(Box<crate::webauthn_js::Reply>),
    Bytes(Vec<u8>),
    Bool(bool),
    Key(StoredCryptoKey),
    Generated(GeneratedKey),
    Export(ExportData),
    /// A KEM's `sharedKey`, as bytes or as a key, with its ciphertext.
    Encapsulated(Box<Output>, Vec<u8>),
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
    /// Each window's `(crypto, crypto.subtle)`; the page's first.
    pub(crate) singletons: Vec<(ObjId, ObjId)>,
    engine: crypto::SubtleEngine,
    key_class: Option<HostClassId>,
    subtle_class: Option<HostClassId>,
    /// The `randomUUID` the `Crypto` operation forwards to once its receiver is checked.
    random_uuid: Option<ObjId>,
    // Wrappers are weak here. The VM's finalizer removes their records, while
    // in-flight jobs and structured clones retain their own Arc.
    keys: HashMap<u64, Arc<StoredCryptoKey>>,
    caps: HashMap<u64, (Capability, usize)>,
    // Budget all pending BufferSource copies, including those being normalized
    // while an algorithm dictionary getter calls SubtleCrypto recursively.
    pending_bytes: usize,
    capturing: Option<usize>,
    pool: Option<Pool>,
}
impl CryptoState {
    pub(crate) fn owns_class(&self, c: HostClassId) -> bool {
        Some(c) == self.key_class || Some(c) == self.subtle_class
    }
    pub(crate) fn mark_roots(&self, tr: &mut GcTracer) {
        for &(crypto, subtle) in &self.singletons {
            tr.mark_obj(crypto);
            tr.mark_obj(subtle)
        }
        if let Some(f) = self.random_uuid {
            tr.mark_obj(f)
        }
        for (cap, _) in self.caps.values() {
            cap.trace(tr)
        }
    }
    // CryptoKey metadata lives in the VM-traced internal slots.
    pub(crate) fn trace_object(&self, _: HostClassId, _: u64, _: &mut GcTracer) {}
    pub(crate) fn finalize_object(&mut self, c: HostClassId, id: u64) {
        if Some(c) == self.key_class {
            self.keys.remove(&id);
        }
    }
    pub(crate) fn shutdown(&mut self) {
        self.engine.cancel();
        self.pool.take();
        self.caps.clear();
        self.pending_bytes = 0;
        self.keys.clear()
    }
    /// Forgets the promises of the documents for which `live` fails: they never settle.
    pub(crate) fn retain_tasks(&mut self, mut live: impl FnMut(crate::frames::FrameTask) -> bool) {
        let pending_bytes = &mut self.pending_bytes;
        self.caps.retain(|_, (cap, bytes)| live(cap.owner()) || { *pending_bytes -= *bytes; false });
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
pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let Some(obj) = h.frames.crypto_slot.and_then(|slot| h.nav_slots[slot].as_obj()) else { return };
    let proto = crate::js_host::nonconstructible(vm, h, "Crypto", "");
    vm.set_object_proto(obj, Some(proto));
    for name in ["getRandomValues", "randomUUID"] {
        let atom = vm.atoms.intern(name);
        let v = own(vm, obj, name);
        vm.delete_own(obj, atom);
        vm.define_value(proto, atom, v, PropFlags::DEFAULT);
    }
    h.sub.crypto.random_uuid = own(vm, proto, "randomUUID").as_obj();
    method(vm, proto, "randomUUID", 0, |cx, t, _| {
        let original = with_host(cx, |vm, h| {
            if !t.as_obj().is_some_and(|o| h.sub.crypto.singletons.iter().any(|s| s.0 == o)) {
                return Err(vm.type_error("Expected Crypto"));
            }
            h.sub.crypto.random_uuid.ok_or_else(|| vm.type_error("Expected Crypto"))
        })?;
        cx.call(JsValue::from_obj(original), t, &[])
    });
    let secure = makepad_web_net::is_potentially_trustworthy(&h.page.url) || h.page.is_file;
    if !secure {
        h.sub.crypto.singletons.push((obj, obj));
        return;
    }
    let s = crate::js_host::nonconstructible(vm, h, "SubtleCrypto", "");
    let k = crate::js_host::nonconstructible(vm, h, "CryptoKey", "");
    let sc = vm.register_host_class("SubtleCrypto");
    let kc = vm.register_host_class("CryptoKey");
    h.sub.crypto.key_class = Some(kc);
    h.sub.crypto.subtle_class = Some(sc);
    let wrapper = vm.alloc_host_object(Some(s), sc, 0, vec![]);
    h.sub.crypto.singletons.push((obj, wrapper));
    accessor(
        vm,
        proto,
        "subtle",
        Some(|cx, t, _| {
            let (vm, h) = host_parts(cx)?;
            match h.sub.crypto.singletons.iter().find(|s| t.as_obj() == Some(s.0)) {
                Some(&(crypto, subtle)) if crypto == subtle => Ok(JsValue::UNDEFINED),
                Some(&(_, subtle)) => Ok(JsValue::from_obj(subtle)),
                None => Err(vm.type_error("Expected Crypto")),
            }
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
    method_for!("getPublicKey", 2, GetPublicKey);
    method_for!("encapsulateKey", 5, EncapsulateKey);
    method_for!("encapsulateBits", 2, EncapsulateBits);
    method_for!("decapsulateKey", 6, DecapsulateKey);
    method_for!("decapsulateBits", 3, DecapsulateBits);
    let constructor = own(vm, vm.global, "SubtleCrypto").as_obj().unwrap();
    method(vm, constructor, "supports", 2, supports);
    accessor(vm, k, "type", Some(key_slot::<0>), None);
    accessor(vm, k, "extractable", Some(key_slot::<1>), None);
    accessor(vm, k, "algorithm", Some(key_slot::<2>), None);
    accessor(vm, k, "usages", Some(key_slot::<3>), None);
}
/// Gives a child window's clone of `crypto` a `SubtleCrypto` of its own, or takes the interfaces
/// away where the child is no secure context; `cloned` maps a page object to its clone. Runs with
/// the child's realm current.
pub(crate) fn install_realm(vm: &mut Vm, h: &mut WebHost, cloned: impl Fn(ObjId) -> Option<ObjId>) {
    let Some(&(page_crypto, _)) = h.sub.crypto.singletons.first() else { return };
    let Some(crypto) = cloned(page_crypto) else { return };
    let secure = crate::frames_nav::realm_doc(vm, h).is_some_and(|doc| h.doc_policy(doc).secure);
    let Some(class) = h.sub.crypto.subtle_class.filter(|_| secure) else {
        if h.sub.crypto.subtle_class.is_some() {
            let (proto, subtle) = (h.proto(vm, "Crypto"), vm.atoms.intern("subtle"));
            vm.delete_own(proto, subtle);
            for name in ["SubtleCrypto", "CryptoKey"] {
                let name = vm.atoms.intern(name);
                vm.delete_own(vm.global, name);
            }
        }
        h.sub.crypto.singletons.push((crypto, crypto));
        return;
    };
    let proto = h.proto(vm, "SubtleCrypto");
    let subtle = vm.alloc_host_object(Some(proto), class, 0, vec![]);
    h.sub.crypto.singletons.push((crypto, subtle));
}
fn branded(vm: &Vm, v: JsValue, class: Option<HostClassId>) -> Option<u64> {
    let (class_id, data_id) = vm.host_data(v.as_obj()?)?;
    (class == Some(class_id)).then_some(data_id)
}
fn key_slot<const I: usize>(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    branded(vm, t, h.sub.crypto.key_class)
        .map(|_| internal(vm, t, I))
        .ok_or_else(|| vm.type_error("Expected CryptoKey"))
}
fn key(cx: &mut JsContext, v: JsValue) -> JsResult<Arc<StoredCryptoKey>> {
    let (vm, h) = host_parts(cx)?;
    branded(vm, v, h.sub.crypto.key_class)
        .and_then(|id| h.sub.crypto.keys.get(&id).cloned())
        .ok_or_else(|| vm.type_error("Expected CryptoKey"))
}
/// A `CryptoKey`'s serialized form (WebCrypto `[Serializable]`): the key record itself, which is
/// immutable and so shared with every clone. Key material never leaves the process: from a
/// message of another process the record is missing, and reading it fails.
#[derive(Clone, Default)]
pub struct WireKey(Option<Arc<StoredCryptoKey>>);
impl std::fmt::Debug for WireKey {
    // Key material stays out of logs.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("CryptoKey") }
}
/// The record of `v` when it is a `CryptoKey`.
pub(crate) fn serialize_key(vm: &Vm, h: &WebHost, v: JsValue) -> Option<WireKey> {
    let id = branded(vm, v, h.sub.crypto.key_class)?;
    h.sub.crypto.keys.get(&id).cloned().map(|k| WireKey(Some(k)))
}
/// A new `CryptoKey` of the current realm for `key`.
pub(crate) fn deserialize_key(vm: &mut Vm, h: &mut WebHost, key: &WireKey) -> JsResult<JsValue> {
    let Some(key) = key.0.clone().filter(|_| h.sub.crypto.key_class.is_some()) else {
        return Err(h.dom_exception(vm, "DataCloneError", "CryptoKey cannot be read here"));
    };
    store(vm, h, key)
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
/// Whether `v` converts to a Web IDL `BufferSource`, attached or not.
fn is_buffer_source(vm: &Vm, v: JsValue) -> bool {
    v.as_obj().is_some_and(|o| vm.is_array_buffer(o) || vm.typed_array_info(o).is_some() || vm.data_view_info(o).is_some())
}
/// Snapshot before returning the promise. Keep one owned buffer across the
/// worker boundary, reserving room for padding or a tag before the first copy.
fn snapshot(cx: &mut JsContext, v: JsValue, spare: usize) -> JsResult<Vec<u8>> {
    let (vm, h) = host_parts(cx)?;
    let Some(data) = vm.as_bytes_view(v) else {
        return if is_buffer_source(vm, v) {
            Ok(vec![])
        } else {
            Err(vm.type_error("Expected a BufferSource"))
        };
    };
    let size = data.len().saturating_add(spare);
    let crypto = &mut h.sub.crypto;
    let mut out = Vec::new();
    if size > vm.budget.max_heap_bytes.saturating_sub(crypto.pending_bytes)
        || out.try_reserve_exact(size).is_err()
    {
        return Err(h.dom_exception(vm, "OperationError", "Insufficient memory for crypto operation"));
    }
    out.extend_from_slice(data);
    if let Some(current) = &mut crypto.capturing {
        *current += size;
        crypto.pending_bytes += size;
    }
    Ok(out)
}
fn bytes(cx: &mut JsContext, v: JsValue) -> JsResult<Vec<u8>> {
    snapshot(cx, v, 0)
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
/// The algorithm's registered name; an unregistered one reads as empty.
fn name(cx: &mut JsContext, v: JsValue) -> JsResult<&'static str> {
    let v = if v.is_object() { prop(cx, v, "name")? } else { v };
    if v.is_undefined() {
        return Err(cx.vm.type_error("Missing algorithm name"));
    }
    let s = cx.to_string(v)?;
    let found = NAMES.iter().chain(&HYBRID_NAMES).find(|n| n.eq_ignore_ascii_case(&s));
    Ok(found.copied().unwrap_or(""))
}
fn hash(cx: &mut JsContext, v: JsValue) -> JsResult<HashAlg> {
    let n = name(cx, v)?;
    named_hash(cx, n)
}
fn named_hash(cx: &mut JsContext, name: &str) -> JsResult<HashAlg> {
    match name {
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
/// An optional `BufferSource` member, empty when absent.
fn optional_bytes(cx: &mut JsContext, dict: JsValue, name: &str) -> JsResult<Vec<u8>> {
    if !dict.is_object() {
        return Ok(vec![]);
    }
    member_bytes(cx, dict, name, true)
}
fn output_length(cx: &mut JsContext, dict: JsValue) -> JsResult<usize> {
    if !dict.is_object() {
        return Err(cx.vm.type_error("Missing outputLength"));
    }
    Ok(integer(cx, dict, "outputLength", u32::MAX.into(), None)? as usize)
}
fn digest_alg(cx: &mut JsContext, v: JsValue) -> JsResult<DigestAlg> {
    let n = name(cx, v)?;
    let strength = if n.ends_with("128") { 128 } else { 256 };
    Ok(match n {
        "SHA3-256" => DigestAlg::Sha3(256),
        "SHA3-384" => DigestAlg::Sha3(384),
        "SHA3-512" => DigestAlg::Sha3(512),
        "cSHAKE128" | "cSHAKE256" => {
            let customization = optional_bytes(cx, v, "customization")?;
            let function_name = optional_bytes(cx, v, "functionName")?;
            DigestAlg::CShake { strength, length_bits: output_length(cx, v)?, function_name, customization }
        }
        "TurboSHAKE128" | "TurboSHAKE256" => {
            let domain = if v.is_object() { integer(cx, v, "domainSeparation", 255, Some(0x1f))? as u8 } else { 0x1f };
            if !(1..=0x7f).contains(&domain) {
                return failed(cx, CryptoError::OperationError("Invalid domain separation byte"));
            }
            DigestAlg::TurboShake { strength, length_bits: output_length(cx, v)?, domain }
        }
        "KT128" | "KT256" => {
            let customization = optional_bytes(cx, v, "customization")?;
            DigestAlg::Kangaroo { strength, length_bits: output_length(cx, v)?, customization }
        }
        _ => DigestAlg::Sha(named_hash(cx, n)?),
    })
}
fn format(cx: &mut JsContext, v: JsValue) -> JsResult<KeyFormat> {
    match cx.to_string(v)?.as_ref() {
        "raw" => Ok(KeyFormat::Raw),
        "raw-secret" => Ok(KeyFormat::RawSecret),
        "raw-public" => Ok(KeyFormat::RawPublic),
        "raw-seed" => Ok(KeyFormat::RawSeed),
        "jwk" => Ok(KeyFormat::Jwk),
        "spki" => Ok(KeyFormat::Spki),
        "pkcs8" => Ok(KeyFormat::Pkcs8),
        _ => Err(cx.vm.type_error("Unknown key format")),
    }
}
/// A `sequence<KeyUsage>`, or with `jwk` a `key_ops` member: any strings, without duplicates.
fn usages(cx: &mut JsContext, v: JsValue, jwk: bool) -> JsResult<KeyUsages> {
    if !v.is_object() {
        return Err(cx.vm.type_error("Expected a sequence of key usages"));
    }
    let mut mask = 0;
    for_each_iterable(cx, v, |cx, v| {
        let s = cx.to_string(v)?;
        let Some(i) = USAGES.iter().position(|u| *u == s.as_ref()) else {
            return if jwk { Ok(()) } else { Err(cx.vm.type_error("Unknown key usage")) };
        };
        if jwk && mask & (1 << i) != 0 {
            return failed(cx, CryptoError::DataError("Duplicate JWK key_ops"));
        }
        mask |= 1 << i;
        Ok(())
    })?;
    Ok(KeyUsages(mask))
}
/// Which operation a key algorithm is normalized for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyOp {
    Generate,
    Import,
    /// The target of `deriveKey`, which needs a key length.
    Length,
}
/// An optional `length` in bits, 0 when absent.
fn mac_length(cx: &mut JsContext, v: JsValue, op: KeyOp) -> JsResult<usize> {
    if !v.is_object() {
        return Ok(0);
    }
    let length = prop(cx, v, "length")?;
    if length.is_undefined() {
        return Ok(0);
    }
    let bits = number(cx, length, u32::MAX.into())?;
    if bits == 0 {
        return failed(
            cx,
            if op == KeyOp::Import {
                CryptoError::DataError("Zero MAC length")
            } else {
                CryptoError::OperationError("Zero MAC length")
            },
        );
    }
    Ok(bits as usize)
}
fn argon2_variant(name: &str) -> Argon2Variant {
    match name {
        "Argon2d" => Argon2Variant::D,
        "Argon2i" => Argon2Variant::I,
        _ => Argon2Variant::Id,
    }
}
fn pq_kind(name: &str) -> Option<PqKind> {
    PqKind::ALL.into_iter().find(|k| k.name() == name)
}
fn key_alg(cx: &mut JsContext, v: JsValue, op: KeyOp) -> JsResult<KeyAlgorithm> {
    let n = name(cx, v)?;
    if let Some(kind) = pq_kind(n) {
        return Ok(KeyAlgorithm::Pq { kind });
    }
    Ok(match n {
        "AES-GCM" | "AES-CBC" | "AES-CTR" | "AES-KW" | "AES-OCB" => {
            let mode = match n {
                "AES-GCM" => AesMode::Gcm,
                "AES-CBC" => AesMode::Cbc,
                "AES-CTR" => AesMode::Ctr,
                "AES-OCB" => AesMode::Ocb,
                _ => AesMode::Kw,
            };
            KeyAlgorithm::Aes {
                mode,
                length_bits: if op == KeyOp::Import { 0 } else { integer(cx, v, "length", 65535, None)? as u16 },
            }
        }
        "ChaCha20-Poly1305" => KeyAlgorithm::ChaCha20Poly1305,
        "HKDF" => KeyAlgorithm::Hkdf,
        "PBKDF2" => KeyAlgorithm::Pbkdf2,
        "Argon2d" | "Argon2i" | "Argon2id" => KeyAlgorithm::Argon2 { variant: argon2_variant(n) },
        "Ed25519" => KeyAlgorithm::Okp { curve: OkpCurve::Ed25519 },
        "Ed448" => KeyAlgorithm::Okp { curve: OkpCurve::Ed448 },
        "X25519" => KeyAlgorithm::Okp { curve: OkpCurve::X25519 },
        "X448" => KeyAlgorithm::Okp { curve: OkpCurve::X448 },
        "HMAC" => {
            let hash = hash_field(cx, v)?;
            KeyAlgorithm::Hmac { hash, length_bits: mac_length(cx, v, op)? }
        }
        "KMAC128" | "KMAC256" => KeyAlgorithm::Kmac {
            strength: if n == "KMAC128" { 128 } else { 256 },
            length_bits: mac_length(cx, v, op)?,
        },
        "ECDH" | "ECDSA" => {
            let c = prop(cx, v, "namedCurve")?;
            if c.is_undefined() {
                return Err(cx.vm.type_error("Missing namedCurve"));
            }
            let curve = match cx.to_string(c)?.as_ref() {
                "P-256" => NamedCurve::P256,
                "P-384" => NamedCurve::P384,
                "P-521" => NamedCurve::P521,
                _ => return unsupported(cx),
            };
            KeyAlgorithm::Ec { kind: if n == "ECDH" { EcAlgKind::Ecdh } else { EcAlgKind::Ecdsa }, curve }
        }
        "RSA-OAEP" | "RSA-PSS" | "RSASSA-PKCS1-v1_5" => {
            let kind = match n {
                "RSA-OAEP" => RsaAlgKind::Oaep,
                "RSA-PSS" => RsaAlgKind::Pss,
                _ => RsaAlgKind::Pkcs1,
            };
            let hash = hash_field(cx, v)?;
            let (modulus_length, public_exponent) = if op == KeyOp::Generate {
                let length = integer(cx, v, "modulusLength", u32::MAX.into(), None)?;
                if !(1024..=crypto::MAX_RSA_BITS as u64).contains(&length) {
                    return failed(cx, CryptoError::OperationError("Invalid RSA modulus length"));
                }
                let e = prop(cx, v, "publicExponent")?;
                if !e.as_obj().is_some_and(|o| {
                    cx.vm.typed_array_info(o).is_some_and(|view| view.kind == makepad_js::object::TypedArrayKind::Uint8)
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
fn tag_bits(cx: &mut JsContext, v: JsValue) -> JsResult<u8> {
    Ok(integer(cx, v, "tagLength", 255, Some(128))? as u8)
}
fn encryption(cx: &mut JsContext, v: JsValue, wrapping: bool) -> JsResult<EncryptParams> {
    Ok(match name(cx, v)? {
        "AES-GCM" => EncryptParams::Gcm {
            iv: member_bytes(cx, v, "iv", false)?,
            aad: member_bytes(cx, v, "additionalData", true)?,
            tag_bits: tag_bits(cx, v)?,
        },
        "AES-OCB" => EncryptParams::Ocb {
            aad: member_bytes(cx, v, "additionalData", true)?,
            iv: member_bytes(cx, v, "iv", false)?,
            tag_bits: tag_bits(cx, v)?,
        },
        "ChaCha20-Poly1305" => {
            let aad = member_bytes(cx, v, "additionalData", true)?;
            let iv = member_bytes(cx, v, "iv", false)?;
            if iv.len() != 12 || tag_bits(cx, v)? != 128 {
                return failed(cx, CryptoError::OperationError("Invalid ChaCha20-Poly1305 parameters"));
            }
            EncryptParams::ChaCha { iv, aad }
        }
        "AES-CBC" => EncryptParams::Cbc { iv: member_bytes(cx, v, "iv", false)? },
        "AES-CTR" => EncryptParams::Ctr {
            counter: member_bytes(cx, v, "counter", false)?,
            length: integer(cx, v, "length", 255, None)? as u8,
        },
        "AES-KW" if wrapping => EncryptParams::Kw,
        "RSA-OAEP" => EncryptParams::Oaep { label: optional_bytes(cx, v, "label")? },
        _ => return unsupported(cx),
    })
}
fn signature(cx: &mut JsContext, v: JsValue) -> JsResult<SignParams> {
    let n = name(cx, v)?;
    if let Some(kind) = pq_kind(n).filter(|k| !k.is_kem()) {
        let context = optional_bytes(cx, v, "context")?;
        if context.len() > 255 {
            return failed(cx, CryptoError::OperationError("Context is longer than 255 bytes"));
        }
        return Ok(SignParams::MlDsa { kind, context });
    }
    Ok(match n {
        "HMAC" => SignParams::Hmac,
        "KMAC128" | "KMAC256" => SignParams::Kmac {
            strength: if n == "KMAC128" { 128 } else { 256 },
            customization: optional_bytes(cx, v, "customization")?,
            length_bits: output_length(cx, v)?,
        },
        "ECDSA" => SignParams::Ecdsa(hash_field(cx, v)?),
        "Ed25519" => SignParams::EdDsa(OkpCurve::Ed25519),
        "Ed448" => {
            if !optional_bytes(cx, v, "context")?.is_empty() {
                return unsupported(cx);
            }
            SignParams::EdDsa(OkpCurve::Ed448)
        }
        "RSASSA-PKCS1-v1_5" => SignParams::Pkcs1,
        "RSA-PSS" => SignParams::Pss { salt_length: integer(cx, v, "saltLength", u32::MAX.into(), None)? as usize },
        _ => return unsupported(cx),
    })
}
/// The passes of one Argon2 derivation. They run on a pool thread that nothing can interrupt, and
/// strong settings need a few (RFC 9106 §4).
const MAX_ARGON2_PASSES: u32 = 100;
/// The parameters of a derivation, with the peer's public key for an agreement.
enum Derivation {
    Peer { name: &'static str, key: Arc<StoredCryptoKey> },
    Kdf(DeriveParams<'static>),
}
fn derivation(cx: &mut JsContext, v: JsValue) -> JsResult<Derivation> {
    let n = name(cx, v)?;
    Ok(match n {
        "ECDH" | "X25519" | "X448" => {
            if !v.is_object() {
                return Err(cx.vm.type_error("Missing public key"));
            }
            let p = prop(cx, v, "public")?;
            let peer = key(cx, p)?;
            Derivation::Peer { name: n, key: peer }
        }
        "HKDF" => Derivation::Kdf(DeriveParams::Hkdf {
            hash: hash_field(cx, v)?,
            info: member_bytes(cx, v, "info", false)?,
            salt: member_bytes(cx, v, "salt", false)?,
        }),
        "PBKDF2" => {
            let hash = hash_field(cx, v)?;
            let iterations = integer(cx, v, "iterations", u32::MAX.into(), None)? as u32;
            let salt = member_bytes(cx, v, "salt", false)?;
            Derivation::Kdf(DeriveParams::Pbkdf2 { hash, salt, iterations })
        }
        "Argon2d" | "Argon2i" | "Argon2id" => {
            let data = optional_bytes(cx, v, "associatedData")?;
            let memory = integer(cx, v, "memory", u32::MAX.into(), None)? as u32;
            let nonce = member_bytes(cx, v, "nonce", false)?;
            let parallelism = integer(cx, v, "parallelism", u32::MAX.into(), None)? as u32;
            let passes = integer(cx, v, "passes", u32::MAX.into(), None)? as u32;
            let secret = optional_bytes(cx, v, "secretValue")?;
            if integer(cx, v, "version", 255, Some(0x13))? != 0x13 {
                return failed(cx, CryptoError::OperationError("Unsupported Argon2 version"));
            }
            // Refused before anything is allocated for it.
            if memory > with_host(cx, |_, h| Ok(h.config.max_argon2_memory_kib))? {
                return failed(cx, CryptoError::OperationError("Argon2 memory exceeds the limit"));
            }
            if passes > MAX_ARGON2_PASSES {
                return failed(cx, CryptoError::OperationError("Argon2 passes exceed the limit"));
            }
            let params = Argon2Params { nonce, parallelism, memory, passes, secret, data };
            Derivation::Kdf(DeriveParams::Argon2 { variant: argon2_variant(n), params })
        }
        _ => return unsupported(cx),
    })
}
fn jwk_input(cx: &mut JsContext, v: JsValue) -> JsResult<JsonWebKey> {
    if !v.is_object() {
        return Err(cx.vm.type_error("Expected a JsonWebKey dictionary"));
    }
    let mut j = JsonWebKey::default();
    for field in ["kty", "alg", "use", "crv", "x", "y", "k", "d", "n", "e", "p", "q", "dp", "dq", "qi", "pub", "priv"] {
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
    match alg {
        KeyAlgorithm::Aes { length_bits, .. } => {
            field(vm, obj, "length", JsValue::number((*length_bits).into()));
        }
        KeyAlgorithm::Hmac { hash, length_bits } => {
            set_hash(vm, *hash);
            field(vm, obj, "length", JsValue::number(*length_bits as f64));
        }
        KeyAlgorithm::Kmac { length_bits, .. } => field(vm, obj, "length", JsValue::number(*length_bits as f64)),
        KeyAlgorithm::Ec { curve, .. } => {
            let v = vm.new_string(curve.name());
            field(vm, obj, "namedCurve", v);
        }
        KeyAlgorithm::Rsa { hash, modulus_length, public_exponent, .. } => {
            set_hash(vm, *hash);
            field(vm, obj, "modulusLength", JsValue::number((*modulus_length).into()));
            let e = vm.new_uint8_array(public_exponent.clone());
            field(vm, obj, "publicExponent", JsValue::from_obj(e));
        }
        _ => {}
    }
    let name = vm.new_string(alg.name());
    field(vm, obj, "name", name);
    JsValue::from_obj(obj)
}
fn store(vm: &mut Vm, h: &mut WebHost, k: impl Into<Arc<StoredCryptoKey>>) -> JsResult<JsValue> {
    let k = k.into();
    let bytes = std::mem::size_of::<StoredCryptoKey>();
    vm.check_alloc(bytes)?;
    vm.heap.note_alloc(bytes);
    let ty = vm.new_string(match k.key_type {
        KeyType::Private => "private",
        KeyType::Public => "public",
        KeyType::Secret => "secret",
    });
    let internal = vec![ty, JsValue::from_bool(k.extractable), alg_object(vm, &k.algorithm), strings(vm, k.usages)];
    let id = h.fresh_id();
    h.sub.crypto.keys.insert(id, k);
    let proto = h.proto(vm, "CryptoKey");
    Ok(JsValue::from_obj(vm.alloc_host_object(Some(proto), h.sub.crypto.key_class.unwrap(), id, internal)))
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
    GetPublicKey,
    EncapsulateKey,
    EncapsulateBits,
    DecapsulateKey,
    DecapsulateBits,
}
fn kem(cx: &mut JsContext, v: JsValue) -> JsResult<PqKind> {
    match pq_kind(name(cx, v)?).filter(|k| k.is_kem()) {
        Some(kind) => Ok(kind),
        None => unsupported(cx),
    }
}
fn check_kem_key(k: &StoredCryptoKey, kind: PqKind) -> crypto::Result<()> {
    if k.algorithm != (KeyAlgorithm::Pq { kind }) {
        return Err(CryptoError::InvalidAccess("Key does not permit this operation"));
    }
    Ok(())
}
/// A KEM's shared secret imported as a symmetric key.
fn shared_key(shared: Vec<u8>, alg: &KeyAlgorithm, ext: bool, u: KeyUsages) -> crypto::Result<StoredCryptoKey> {
    crypto::import_key(KeyFormat::RawSecret, &ImportData::Bytes(shared), alg, ext, u)
}
/// Whether a deriving key of `limit` bits (any number when `None`) can fill `target`.
fn fits(target: &KeyAlgorithm, limit: Option<usize>) -> bool {
    if target.is_kdf() {
        return true;
    }
    !target.is_asymmetric() && target.secret_bits().is_ok_and(|bits| limit.is_none_or(|limit| bits <= limit))
}
/// The most bits a derivation can give, and whether it can give `length`.
fn derive_limit(p: &Derivation, length: Option<Option<usize>>) -> (Option<usize>, bool) {
    let (limit, ok) = match p {
        Derivation::Peer { name, key } => {
            let limit = match &key.algorithm {
                KeyAlgorithm::Ec { curve, .. } => curve.bytes() * 8,
                KeyAlgorithm::Okp { curve } => curve.key_len() * 8,
                _ => 0,
            };
            (Some(limit), key.key_type == KeyType::Public && key.algorithm.name() == *name)
        }
        Derivation::Kdf(DeriveParams::Hkdf { hash, .. }) => (Some(255 * hash.bytes() * 8), true),
        Derivation::Kdf(DeriveParams::Pbkdf2 { iterations, .. }) => (None, *iterations != 0),
        Derivation::Kdf(_) => (None, true),
    };
    let ok = ok
        && match length {
            None => true,
            Some(None) => matches!(p, Derivation::Peer { .. }),
            Some(Some(n)) => {
                limit.is_none_or(|limit| n <= limit) && (matches!(p, Derivation::Peer { .. }) || n % 8 == 0)
            }
        };
    (limit, ok)
}
/// `SubtleCrypto.supports`: whether the operation's normalization and parameter checks pass.
fn supported(cx: &mut JsContext, operation: &str, a: &[JsValue]) -> JsResult<bool> {
    let v = arg(a, 1);
    let extra = arg(a, 2);
    let exportable = |cx: &mut JsContext, v: JsValue| -> JsResult<bool> {
        let n = name(cx, v)?;
        let kdf = n == "HKDF" || n == "PBKDF2" || n.starts_with("Argon2");
        let digest = n.starts_with("SHA") || n.starts_with("cSHAKE") || n.starts_with("TurboSHAKE") || n.starts_with("KT");
        Ok(!n.is_empty() && !kdf && !digest)
    };
    Ok(match operation {
        "digest" => {
            digest_alg(cx, v)?;
            true
        }
        "generateKey" => {
            let alg = key_alg(cx, v, KeyOp::Generate)?;
            match &alg {
                KeyAlgorithm::Rsa { modulus_length, public_exponent, .. } => {
                    crypto::check_rsa_parameters(*modulus_length, public_exponent).is_ok()
                }
                _ => !alg.is_kdf() && (alg.is_asymmetric() || alg.secret_bits().is_ok()),
            }
        }
        "importKey" => {
            key_alg(cx, v, KeyOp::Import)?;
            true
        }
        "exportKey" => exportable(cx, v)?,
        "sign" | "verify" => {
            signature(cx, v)?;
            true
        }
        "encrypt" | "decrypt" => match encryption(cx, v, false)? {
            EncryptParams::Gcm { tag_bits, .. } => matches!(tag_bits, 32 | 64 | 96 | 104 | 112 | 120 | 128),
            EncryptParams::Ocb { iv, tag_bits, .. } => {
                (1..=15).contains(&iv.len()) && matches!(tag_bits, 64 | 96 | 128)
            }
            EncryptParams::Cbc { iv } => iv.len() == 16,
            EncryptParams::Ctr { counter, length } => counter.len() == 16 && (1..=128).contains(&length),
            _ => true,
        },
        "wrapKey" | "unwrapKey" => {
            encryption(cx, v, true)?;
            if extra.is_undefined() {
                true
            } else if operation == "wrapKey" {
                exportable(cx, extra)?
            } else {
                key_alg(cx, extra, KeyOp::Import)?;
                true
            }
        }
        "deriveBits" => {
            let p = derivation(cx, v)?;
            let length = if extra.is_nullish() { None } else { Some(number(cx, extra, u32::MAX.into())? as usize) };
            derive_limit(&p, Some(length)).1
        }
        "deriveKey" => {
            let p = derivation(cx, v)?;
            let (limit, ok) = derive_limit(&p, None);
            if extra.is_undefined() {
                ok
            } else {
                key_alg(cx, extra, KeyOp::Import)?;
                let target = key_alg(cx, extra, KeyOp::Length)?;
                ok && fits(&target, limit)
            }
        }
        // Asked of an algorithm name alone, without the members an import would need.
        "getPublicKey" => {
            let n = name(cx, v)?;
            pq_kind(n).is_some()
                || matches!(n, "Ed25519" | "Ed448" | "X25519" | "X448" | "ECDH" | "ECDSA")
                || matches!(n, "RSA-OAEP" | "RSA-PSS" | "RSASSA-PKCS1-v1_5")
        }
        "encapsulateKey" | "encapsulateBits" | "decapsulateKey" | "decapsulateBits" => {
            kem(cx, v)?;
            if extra.is_undefined() {
                true
            } else {
                // The 256-bit shared secret has to be a whole key of the target algorithm.
                match key_alg(cx, extra, KeyOp::Import)? {
                    KeyAlgorithm::Hmac { length_bits, .. } | KeyAlgorithm::Kmac { length_bits, .. } => {
                        length_bits == 0 || length_bits == 256
                    }
                    alg => !alg.is_asymmetric(),
                }
            }
        }
        _ => false,
    })
}
fn supports(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    if a.len() < 2 {
        return Err(cx.vm.type_error("SubtleCrypto.supports needs an operation and an algorithm"));
    }
    let operation = cx.to_string(arg(a, 0))?;
    Ok(JsValue::from_bool(supported(cx, &operation, a).unwrap_or(false)))
}
fn job(cx: &mut JsContext, op: Op, a: &[JsValue]) -> JsResult<Job> {
    let (rng, engine) = with_host(cx, |_, h| Ok((h.config.random_bytes, h.sub.crypto.engine.clone())))?;
    let v = |i| arg(a, i);
    let task: Job = match op {
        Op::Digest => {
            let alg = digest_alg(cx, v(0))?;
            let data = bytes(cx, v(1))?;
            Box::new(move || crypto::digest_with(&alg, &data).map(Output::Bytes))
        }
        Op::Generate => {
            let alg = key_alg(cx, v(0), KeyOp::Generate)?;
            let ext = cx.vm.truthy(v(1));
            let u = usages(cx, v(2), false)?;
            if alg.is_kdf() {
                return unsupported(cx);
            }
            Box::new(move || engine.generate_key(&alg, ext, u, rng).map(Output::Generated))
        }
        Op::Import => {
            let f = format(cx, v(0))?;
            // Web IDL converts the arguments, the algorithm is normalized (which runs page
            // getters), and only then are the key bytes copied.
            let jwk = if f == KeyFormat::Jwk {
                Some(jwk_input(cx, v(1))?)
            } else if is_buffer_source(cx.vm, v(1)) {
                None
            } else {
                return Err(cx.vm.type_error("Expected a BufferSource"));
            };
            let alg = key_alg(cx, v(2), KeyOp::Import)?;
            let data = match jwk {
                Some(jwk) => ImportData::Jwk(jwk),
                None => ImportData::Bytes(bytes(cx, v(1))?),
            };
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
            let data = snapshot(cx, v(2), if op == Op::Encrypt { 16 } else { 0 })?;
            Box::new(move || {
                if op == Op::Encrypt {
                    engine.encrypt_owned(&k, &params, data, rng)
                } else {
                    engine.decrypt_owned(&k, &params, data, rng)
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
            let params = derivation(cx, v(0))?;
            let base = key(cx, v(1))?;
            let target = if op == Op::DeriveKey {
                Some((key_alg(cx, v(2), KeyOp::Length)?, cx.vm.truthy(v(3)), usages(cx, v(4), false)?))
            } else {
                None
            };
            let length = if op == Op::DeriveBits && !v(2).is_nullish() {
                Some(number(cx, v(2), u32::MAX.into())? as usize)
            } else {
                None
            };
            Box::new(move || {
                // An agreement's operation, private key and peer all name one algorithm.
                let peer;
                let p = match params {
                    Derivation::Peer { name, key } => {
                        if base.algorithm.name() != name {
                            return Err(CryptoError::InvalidAccess("Key does not permit this operation"));
                        }
                        peer = key;
                        if name == "ECDH" {
                            DeriveParams::Ecdh(&peer)
                        } else {
                            DeriveParams::Okp(&peer)
                        }
                    }
                    Derivation::Kdf(params) => params,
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
            let k = key(cx, v(2))?;
            let p = encryption(cx, v(3), true)?;
            let alg = key_alg(cx, v(4), KeyOp::Import)?;
            let data = bytes(cx, v(1))?;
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
        Op::GetPublicKey => {
            let k = key(cx, v(0))?;
            let u = usages(cx, v(1), false)?;
            Box::new(move || crypto::get_public_key(&k, u).map(Output::Key))
        }
        Op::EncapsulateKey | Op::EncapsulateBits => {
            let kind = kem(cx, v(0))?;
            let k = key(cx, v(1))?;
            let (usage, target) = if op == Op::EncapsulateKey {
                let target = (key_alg(cx, v(2), KeyOp::Import)?, cx.vm.truthy(v(3)), usages(cx, v(4), false)?);
                (KeyUsages::ENCAPSULATE_KEY, Some(target))
            } else {
                (KeyUsages::ENCAPSULATE_BITS, None)
            };
            Box::new(move || {
                check_kem_key(&k, kind)?;
                let (shared, ciphertext) = crypto::encapsulate(&k, usage, rng)?;
                let shared = match target {
                    Some((alg, ext, u)) => Output::Key(shared_key(shared, &alg, ext, u)?),
                    None => Output::Bytes(shared),
                };
                Ok(Output::Encapsulated(Box::new(shared), ciphertext))
            })
        }
        Op::DecapsulateKey | Op::DecapsulateBits => {
            let kind = kem(cx, v(0))?;
            let k = key(cx, v(1))?;
            let ciphertext = bytes(cx, v(2))?;
            let (usage, target) = if op == Op::DecapsulateKey {
                let target = (key_alg(cx, v(3), KeyOp::Import)?, cx.vm.truthy(v(4)), usages(cx, v(5), false)?);
                (KeyUsages::DECAPSULATE_KEY, Some(target))
            } else {
                (KeyUsages::DECAPSULATE_BITS, None)
            };
            Box::new(move || {
                check_kem_key(&k, kind)?;
                let shared = crypto::decapsulate(&k, usage, &ciphertext)?;
                Ok(match target {
                    Some((alg, ext, u)) => Output::Key(shared_key(shared, &alg, ext, u)?),
                    None => Output::Bytes(shared),
                })
            })
        }
    };
    Ok(task)
}
fn submit(cx: &mut JsContext, cap: Capability, task: Job, bytes: usize) -> JsResult<()> {
    let (vm, h) = host_parts(cx)?;
    let id = h.fresh_id();
    let pool = h.sub.crypto.pool.get_or_insert_with(|| Pool::new(h.config.wake.clone()));
    pool.submit(id, task).map_err(|e| error(vm, h, e))?;
    h.sub.crypto.caps.insert(id, (cap, bytes));
    Ok(())
}
pub(crate) fn submit_webauthn(
    cx: &mut JsContext,
    cap: Capability,
    task: impl FnOnce() -> crate::webauthn_js::Reply + Send + 'static,
) -> JsResult<()> {
    submit(cx, cap, Box::new(move || Ok(Output::WebAuthn(Box::new(task())))), 0)
}
fn invoke(cx: &mut JsContext, t: JsValue, a: &[JsValue], op: Op) -> JsResult<JsValue> {
    Capability::start(cx, |cx, cap| {
        let outer = with_host(cx, |vm, h| {
            branded(vm, t, h.sub.crypto.subtle_class).ok_or_else(|| vm.type_error("Expected SubtleCrypto"))?;
            Ok(h.sub.crypto.capturing.replace(0))
        })?;
        let task = job(cx, op, a);
        let bytes = with_host(cx, |_, h| Ok(std::mem::replace(&mut h.sub.crypto.capturing, outer).unwrap()))?;
        let queued = task.and_then(|task| submit(cx, cap, task, bytes));
        if queued.is_err() {
            with_host(cx, |_, h| {
                h.sub.crypto.pending_bytes -= bytes;
                Ok(())
            })?;
        }
        queued
    })
}
fn output(cx: &mut JsContext, out: Output) -> JsResult<JsValue> {
    if let Output::Encapsulated(shared, ciphertext) = out {
        let shared = output(cx, *shared)?;
        cx.root(shared);
        return with_host(cx, |vm, _| {
            vm.check_alloc(ciphertext.len())?;
            let o = vm.new_object();
            field(vm, o, "sharedKey", shared);
            let ciphertext = vm.new_array_buffer(ciphertext);
            field(vm, o, "ciphertext", JsValue::from_obj(ciphertext));
            Ok(JsValue::from_obj(o))
        });
    }
    with_host(cx, |vm, h| match out {
        Output::WebAuthn(reply) => crate::webauthn_js::finish(vm, h, *reply),
        Output::Bytes(b) | Output::Export(ExportData::Bytes(b)) => {
            vm.check_block_len(b.len())?;
            vm.check_alloc(b.len())?;
            Ok(JsValue::from_obj(vm.new_array_buffer(b)))
        }
        Output::Bool(b) => Ok(JsValue::from_bool(b)),
        Output::Export(ExportData::Jwk(j)) => Ok(jwk_output(vm, j)),
        Output::Key(k) | Output::Generated(GeneratedKey::Secret(k)) => store(vm, h, k),
        Output::Generated(GeneratedKey::Pair { public, private }) => {
            let o = vm.new_object();
            let p = store(vm, h, public)?;
            field(vm, o, "publicKey", p);
            let k = store(vm, h, private)?;
            field(vm, o, "privateKey", k);
            Ok(JsValue::from_obj(o))
        }
        Output::Encapsulated(..) => unreachable!("built above"),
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
            let Some((cap, bytes)) = self.host.sub.crypto.caps.remove(&reply.id) else { continue };
            self.host.sub.crypto.pending_bytes -= bytes;
            // Once its document is gone the promise never settles, and no realm makes its result.
            if !self.host.frame_task_live(cap.owner()) {
                continue;
            }
            // In the window that asked: a frame of another origin gets nothing made by the page's.
            if !self.invoke_callback(|cx| crate::frames::with_frame(cx, Some(cap.owner().frame), |cx| {
                cap.root(cx);
                let value = match reply.value {
                    Ok(out) => output(cx, out),
                    Err(e) => failed(cx, e),
                };
                cap.settle(cx, value)
            })) { return; }
            self.microtasks_in(cap.owner().frame, events);
            self.after_turn(events);
        }
    }
}

#[test]
fn crypto_key_handles_follow_js_reachability() {
    use makepad_web_types::{FixedTextMeasurer, PageCommand, Size};
    let mut page = PageSession::with_transport(
        Size::new(480., 320.), crate::RuntimeConfig::default(), makepad_web_net::MockTransport::default(),
    );
    page.handle_command(
        PageCommand::LoadHtml { base_url: "https://example.com/".into(), html: "<title>keys</title>".into() },
        &mut FixedTextMeasurer,
    );
    let key = Arc::new(crypto::import_key(
        KeyFormat::Raw, &ImportData::Bytes(vec![7; 16]), &KeyAlgorithm::Aes { mode: AesMode::Gcm, length_bits: 128 },
        false, KeyUsages(KeyUsages::ENCRYPT),
    ).unwrap());
    let js = page.js.as_mut().unwrap();
    let handles = js.with_context(Some(&mut page.host), |cx| with_host(cx, |vm, h| {
        let keys = (0..4097).map(|_| store(vm, h, key.clone())).collect::<JsResult<Vec<_>>>()?;
        Ok(JsValue::from_obj(vm.new_array(keys)))
    })).unwrap();
    js.set_global("held", handles);
    page.collect_garbage();
    assert_eq!(page.host.sub.crypto.keys.len(), 4097);
    page.js.as_mut().unwrap().set_global("held", JsValue::UNDEFINED);
    page.collect_garbage();
    assert!(page.host.sub.crypto.keys.is_empty());
    assert_eq!(Arc::strong_count(&key), 1);
}
