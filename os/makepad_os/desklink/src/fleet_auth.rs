//! Fleet credentials sign the identity, role, expiry, address binding and P-256 point.
//! The Hello proof binds that identity to this TLS server's certificate.
use makepad_os_net::{crypto, tls13::TlsServerConfig};
use std::collections::BTreeSet;
use std::fmt::Write;
use std::net::{IpAddr, Ipv4Addr};

const PROOF_WINDOW: u64 = 300;

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        write!(&mut s, "{b:02x}").unwrap();
    }
    s
}

fn unhex<const N: usize>(text: &str) -> Result<[u8; N], String> {
    let mut digits = text.bytes().filter(|&b| b != b':');
    let mut out = [0; N];
    for byte in &mut out {
        let mut digit = || digits.next().and_then(|b| (b as char).to_digit(16)).ok_or_else(|| "Malformed".to_string());
        *byte = ((digit()? << 4) + digit()?) as u8;
    }
    if digits.next().is_some() {
        return Err("Malformed".into());
    }
    Ok(out)
}

struct Credential<'a> {
    name: &'a str,
    role: &'a str,
    expiry: u64,
    from: Option<IpAddr>,
    point: [u8; 65],
}

impl<'a> Credential<'a> {
    fn verify(text: &'a str, root: &[u8; 65]) -> Result<Self, String> {
        let mut fields = text.trim().split('.');
        let mut next = || fields.next().ok_or_else(|| "Malformed".to_string());
        if next()? != "mkid1" {
            return Err("Malformed".into());
        }
        let name = next()?;
        let role = next()?;
        let expiry: u64 = next()?.parse().map_err(|_| "Malformed")?;
        let from = next()?;
        let point: [u8; 65] = unhex(next()?)?;
        let sig = unhex(next()?)?;
        if fields.next().is_some()
            || point[0] != 4
            || !matches!(role, "node" | "device" | "paired")
            || name.is_empty()
            || name.len() > 64
            || !name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
        {
            return Err("Malformed".into());
        }
        let (from, from_text) = match from {
            "-" => (None, "-".to_string()),
            _ if from.len() == 8 => {
                let b = unhex::<4>(from)?;
                (Some(IpAddr::from(b)), hex(&b))
            }
            _ if from.len() == 32 => {
                let b = unhex::<16>(from)?;
                (Some(IpAddr::from(b)), hex(&b))
            }
            _ => return Err("Malformed".into()),
        };
        let signed = format!("mkid1 cred|{name}|{role}|{expiry}|{from_text}|{}", hex(&point));
        if !crypto::p256_verify(root, signed.as_bytes(), &sig) {
            return Err("NotFleet".into());
        }
        Ok(Self { name, role, expiry, from, point })
    }
}

/// Extracts the node/device name from an `mkid1.<name>.<role>...` credential string
/// without verifying the signature (used to choose the TLS certificate CN before loading).
pub fn credential_name(cred_text: &str) -> Option<&str> {
    let mut parts = cred_text.trim().split('.');
    if parts.next()? != "mkid1" {
        return None;
    }
    let name = parts.next()?;
    if name.is_empty() || name.len() > 64 {
        return None;
    }
    Some(name)
}

pub struct FleetServerAuth {
    root: [u8; 65],
    node_name: String,
    config: TlsServerConfig,
    fingerprint: String,
    nat_gateway: Option<[u8; 4]>,
    allow_node: bool,
    revoked: BTreeSet<String>,
    replay: BTreeSet<(u64, [u8; 65], [u8; 32])>,
}

impl FleetServerAuth {
    pub fn load_from_store_paths(
        key_hex: &str,
        cred_text: &str,
        root_pub_hex: &str,
        common_name: &str,
        nat_gateway: Option<[u8; 4]>,
        allow_node: bool,
    ) -> Result<Self, String> {
        let root = unhex(root_pub_hex.trim())?;
        let key = unhex::<97>(key_hex.trim())?;
        let text = cred_text.trim();
        let credential = Credential::verify(text, &root)?;
        if Some(credential.point) != crypto::p256_public_from_secret(key[65..].try_into().unwrap()) || key[..65] != credential.point {
            return Err("the fleet credential and private key do not match".into());
        }
        let cert_der = crypto::build_p256_x509_cert(&key, common_name, Some(text.as_bytes()));
        let fingerprint = hex(&crypto::sha256(&cert_der));
        Ok(Self {
            root,
            node_name: credential.name.to_string(),
            config: TlsServerConfig { cert_der, key_x963: key },
            fingerprint,
            nat_gateway,
            allow_node,
            revoked: BTreeSet::new(),
            replay: BTreeSet::new(),
        })
    }

    pub fn node_name(&self) -> &str {
        &self.node_name
    }

    pub fn set_revoked(&mut self, text: &str) {
        self.revoked = text.lines().map(str::trim).filter(|s| !s.is_empty() && !s.starts_with('#')).map(str::to_owned).collect();
    }

    pub fn tls_server_config(&self) -> TlsServerConfig {
        self.config.clone()
    }

    pub fn verify_hello_auth(&mut self, auth: &str, peer_ip: [u8; 4], now_secs: u64) -> Result<String, String> {
        let proof = auth.trim().strip_prefix("MKID ").ok_or("Malformed")?.trim();
        let (rest, signature) = proof.rsplit_once('.').ok_or("Malformed")?;
        let (text, time) = rest.rsplit_once('.').ok_or("Malformed")?;
        let time: u64 = time.parse().map_err(|_| "Malformed")?;
        if now_secs.abs_diff(time) > PROOF_WINDOW {
            return Err("Stale".into());
        }
        let sig = unhex::<64>(signature)?;
        let cred = Credential::verify(text, &self.root)?;
        if cred.expiry <= now_secs {
            return Err("Expired".into());
        }
        if self.revoked.contains(cred.name) {
            return Err("Revoked".into());
        }
        if !(cred.role == "device" || self.allow_node && cred.role == "node") {
            return Err("WrongRole".into());
        }
        let bound = match cred.from {
            Some(IpAddr::V4(ip)) => Some(ip),
            Some(IpAddr::V6(ip)) => ip.to_ipv4_mapped(),
            None => None,
        };
        if bound != Some(Ipv4Addr::from(peer_ip)) && !(self.nat_gateway == Some(peer_ip) && cred.from.is_some()) {
            return Err("WrongAddress".into());
        }
        let msg = format!("mkid1 proof|{}|{time}", self.fingerprint);
        if !crypto::p256_verify(&cred.point, msg.as_bytes(), &sig) {
            return Err("BadProof".into());
        }
        while self.replay.first().is_some_and(|(t, ..)| t.saturating_add(PROOF_WINDOW) < now_secs) {
            self.replay.pop_first();
        }
        if !self.replay.insert((time, cred.point, sig[..32].try_into().unwrap())) {
            return Err("Replayed".into());
        }
        Ok(cred.name.to_string())
    }
}

#[cfg(test)]
#[test]
fn mkid_proof_verify_replay_and_expiry() {
    fn issue(root: &[u8; 32], name: &str, role: &str, from: &str, key: &[u8; 97]) -> String {
        let point = hex(&key[..65]);
        let msg = format!("mkid1 cred|{name}|{role}|9999|{from}|{point}");
        let sig = crypto::p256_sign_rfc6979(root, msg.as_bytes()).unwrap();
        format!("mkid1.{name}.{role}.9999.{from}.{point}.{}", hex(&sig))
    }
    let root = [1u8; 32];
    let guest = crypto::p256_key_from_secret(&[2; 32]).unwrap();
    let viewer = crypto::p256_key_from_secret(&[3; 32]).unwrap();
    let guest_cred = issue(&root, "desktop", "node", "-", &guest);
    let viewer_cred = issue(&root, "viewer", "device", "c0000201", &viewer);
    let root_pub = hex(&crypto::p256_public_from_secret(&root).unwrap());
    let gw = [10, 0, 2, 2];
    let mut verifier = FleetServerAuth::load_from_store_paths(&hex(&guest), &guest_cred, &root_pub, "desktop", Some(gw), false).unwrap();
    let cert = &verifier.config.cert_der;
    assert_eq!(crypto::parse_x509_leaf(cert).unwrap().fleet_identity, Some(guest_cred.as_bytes()));
    let proof = |fp: &str| {
        let sig = crypto::p256_sign_rfc6979(&[3; 32], format!("mkid1 proof|{fp}|1000").as_bytes()).unwrap();
        format!("MKID {viewer_cred}.1000.{}", hex(&sig))
    };
    let valid = proof(&hex(&crypto::sha256(cert)));
    assert_eq!(verifier.verify_hello_auth(&valid, [192, 0, 2, 2], 1000).unwrap_err(), "WrongAddress");
    assert_eq!(verifier.verify_hello_auth(&proof(&hex(&[0; 32])), gw, 1000).unwrap_err(), "BadProof");
    assert_eq!(verifier.verify_hello_auth(&valid, gw, 1000).unwrap(), "viewer");
    let (rest, sig) = valid.rsplit_once('.').unwrap();
    assert_eq!(verifier.verify_hello_auth(&format!("{rest}.{}", sig.to_uppercase()), gw, 1000).unwrap_err(), "Replayed");
    assert_eq!(verifier.verify_hello_auth(&valid, gw, 1301).unwrap_err(), "Stale");
    verifier.set_revoked("viewer\n");
    assert_eq!(verifier.verify_hello_auth(&valid, gw, 1000).unwrap_err(), "Revoked");
}
