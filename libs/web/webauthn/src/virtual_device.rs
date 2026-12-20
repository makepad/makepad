//! An explicitly injected, deterministic CTAP2 authenticator for tests.
//! No platform path creates one or shares its credentials.
use super::*;
use crypto::SecretBytes;
use makepad_os_net::crypto::{p256_public_from_secret, p256_sign_rfc6979};
use std::sync::Mutex;

struct Key {
    id: Vec<u8>,
    rp: String,
    user: Vec<u8>,
    resident: bool,
    secret: SecretBytes,
    counter: u32,
}

impl Key {
    fn sign(&self, data: &[u8], hash: &[u8]) -> Result<Vec<u8>> {
        let msg = [data, hash].concat();
        let sig = p256_sign_rfc6979(self.secret.as_bytes().try_into().map_err(|_| Data)?, &msg).ok_or(Data)?;
        let mut der = vec![0x30, 0];
        for component in sig.chunks_exact(32) {
            let bytes = &component[component.iter().position(|&b| b != 0).ok_or(Data)?..];
            let pad = bytes[0] >= 128;
            der.extend_from_slice(&[2, bytes.len() as u8 + u8::from(pad)]);
            if pad { der.push(0); }
            der.extend_from_slice(bytes);
        }
        der[1] = (der.len() - 2) as u8;
        Ok(der)
    }
}

struct Device {
    seed: SecretBytes,
    sequence: u64,
    keys: Vec<Key>,
    present: bool,
    verified: bool,
    pending: Vec<(Vec<u8>, Vec<u8>)>,
}

pub struct VirtualAuthenticator(Mutex<Device>);

impl VirtualAuthenticator {
    pub fn new(seed: [u8; 32]) -> Self {
        Self(Mutex::new(Device {
            seed: SecretBytes::new(seed.to_vec()), sequence: 0, keys: vec![], present: true, verified: true, pending: vec![],
        }))
    }

    pub fn set_user(&self, present: bool, verified: bool) {
        let mut device = self.0.lock().unwrap_or_else(|e| e.into_inner());
        device.present = present;
        device.verified = verified;
    }
}

impl AuthenticatorBackend for VirtualAuthenticator {
    fn transact(&self, command: &[u8]) -> Result<Vec<u8>> {
        let mut device = self.0.lock().map_err(|_| NotAllowed)?;
        let frame = match device.run(command) {
            Ok(data) => [vec![0], data].concat(),
            Err(Error::InvalidState) => vec![0x19],
            Err(NotSupported) => vec![0x26],
            Err(NotAllowed) => vec![0x2e],
            Err(Security) => vec![0x27],
            Err(Data) => vec![0x12],
        };
        Ok(frame)
    }
}

impl Device {
    fn run(&mut self, command: &[u8]) -> Result<Vec<u8>> {
        let (&cmd, data) = command.split_first().ok_or(Data)?;
        if cmd != 8 { self.pending.clear(); }
        if cmd == GET_INFO && data.is_empty() {
            return Ok(Map(vec![
                (Int(1), Array(vec![Text("FIDO_2_0")])), (Int(3), Bytes(&[0; 16])),
                (Int(4), Map(vec![(Text("rk"), Bool(true)), (Text("up"), Bool(true)), (Text("uv"), Bool(true))])),
            ]).encode());
        }
        if !self.present { return Err(Security); }
        if cmd == 8 && data.is_empty() {
            let (id, hash) = self.pending.pop().ok_or(NotAllowed)?;
            return self.assertion(&id, &hash, 1);
        }
        let params = decode(data)?;
        let (hash_key, options_key) = match cmd {
            MAKE_CREDENTIAL => (1, 7),
            GET_ASSERTION => (2, 5),
            _ => return Err(NotSupported),
        };
        let hash = params.get(Int(hash_key))?.bytes()?;
        if hash.len() != 32 { return Err(Data); }
        let option = |name| params.find(Int(options_key)).and_then(|o| o.find(Text(name))) == Some(&Bool(true));
        if option("uv") && !self.verified { return Err(Security); }
        if cmd == MAKE_CREDENTIAL {
            let rp = params.get(Int(2))?.get(Text("id"))?.text()?;
            let user = params.get(Int(3))?.get(Text("id"))?.bytes()?;
            if !(1..=64).contains(&user.len()) { return Err(Data); }
            if !params.get(Int(4))?.items()?.iter().any(|alg| alg.find(Text("alg")) == Some(&Int(-7))
                && alg.find(Text("type")) == Some(&Text("public-key"))) { return Err(NotSupported); }
            if let Some(exclude) = params.find(Int(5)) {
                for desc in exclude.items()? {
                    let id = descriptor_id(desc)?;
                    if self.keys.iter().any(|k| k.rp == rp && k.id == id) { return Err(Error::InvalidState); }
                }
            }
            return self.create(rp, user, option("rk"), hash);
        }
        let rp = params.get(Int(1))?.text()?;
        let mut matches = vec![];
        if let Some(allow) = params.find(Int(3)) {
            for desc in allow.items()? {
                let id = descriptor_id(desc)?;
                if self.keys.iter().any(|k| k.rp == rp && k.id == id) {
                    matches.push(id.to_vec());
                    break;
                }
            }
        } else {
            matches.extend(self.keys.iter().filter(|k| k.rp == rp && k.resident).map(|k| k.id.clone()));
        }
        let id = matches.pop().ok_or(NotAllowed)?;
        self.pending.extend(matches.into_iter().map(|id| (id, hash.to_vec())));
        self.assertion(&id, hash, 1 + self.pending.len())
    }

    fn create(&mut self, rp: &str, user: &[u8], resident: bool, hash: &[u8]) -> Result<Vec<u8>> {
        let (secret, point) = loop {
            self.sequence = self.sequence.checked_add(1).ok_or(NotAllowed)?;
            let secret = SecretBytes::new(crypto::hmac(HashAlg::Sha256, self.seed.as_bytes(),
                &[b"test ES256", &self.sequence.to_be_bytes(), rp.as_bytes()]));
            if let Some(point) = p256_public_from_secret(secret.as_bytes().try_into().map_err(|_| Data)?) { break (secret, point); }
        };
        let key = Key { id: sha256(&point), rp: rp.to_owned(), user: user.to_vec(), resident, secret, counter: 0 };
        let mut auth = sha256(rp.as_bytes());
        auth.push(UP | AT | if self.verified { UV } else { 0 });
        auth.extend_from_slice(&[0; 20]);
        auth.extend_from_slice(&(key.id.len() as u16).to_be_bytes());
        auth.extend_from_slice(&key.id);
        auth.extend(Map(vec![
            (Int(1), Int(2)), (Int(3), Int(-7)), (Int(-1), Int(1)),
            (Int(-2), Bytes(&point[1..33])), (Int(-3), Bytes(&point[33..])),
        ]).encode());
        let sig = key.sign(&auth, hash)?;
        if resident { self.keys.retain(|k| !k.resident || k.rp != rp || k.user != user); }
        self.keys.push(key);
        Ok(Map(vec![(Int(1), Text("packed")), (Int(2), Bytes(&auth)),
            (Int(3), Map(vec![(Text("alg"), Int(-7)), (Text("sig"), Bytes(&sig))]))]).encode())
    }

    fn assertion(&mut self, id: &[u8], hash: &[u8], count: usize) -> Result<Vec<u8>> {
        let key = self.keys.iter_mut().find(|k| k.id == id).ok_or(NotAllowed)?;
        key.counter = key.counter.checked_add(1).ok_or(NotAllowed)?;
        let mut auth = sha256(key.rp.as_bytes());
        auth.push(UP | if self.verified { UV } else { 0 });
        auth.extend_from_slice(&key.counter.to_be_bytes());
        let sig = key.sign(&auth, hash)?;
        let mut response = vec![
            (Int(1), descriptor(&key.id)), (Int(2), Bytes(&auth)), (Int(3), Bytes(&sig)),
            (Int(4), Map(vec![(Text("id"), Bytes(&key.user))])),
        ];
        if count > 1 { response.push((Int(5), Int(count as i64))); }
        Ok(Map(response).encode())
    }
}
