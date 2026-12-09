//! IEEE 802.11 SAE, ECC group 19 with the hunting-and-pecking password element.
#![forbid(unsafe_code)]

use crate::crypto::{
    constant_time_eq, hmac_sha256, p256_ecdh, p256_from_x_and_parity, p256_point_add, p256_point_mul, p256_point_neg,
    p256_sae_scalar_valid, p256_scalar_add_mod_n,
};
use crate::wifi_ccmp::kdf_sha256;
use crate::wifi_wpa::WifiError;

pub const SAE_GROUP_P256: u16 = 19;
const SAE_HP_ITERS: u8 = 40;
const PRIME: [u8; 32] = [
    0xff, 0xff, 0xff, 0xff, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff,
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SaeCommit {
    pub group: u16,
    pub scalar: [u8; 32],
    pub element: [u8; 64],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SaeConfirm {
    pub send_confirm: u16,
    pub confirm: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SaeKeys {
    pub pmk: [u8; 32],
    pub pmkid: [u8; 16],
    pub kck: [u8; 32],
}

fn confirm(kck: &[u8; 32], counter: u16, sender: &SaeCommit, receiver: &SaeCommit) -> SaeConfirm {
    SaeConfirm {
        send_confirm: counter,
        confirm: hmac_sha256(kck, &[&counter.to_le_bytes(), &sender.scalar, &sender.element, &receiver.scalar, &receiver.element]),
    }
}

pub struct SaePeer {
    pwe: [u8; 65],
    local: Option<([u8; 32], SaeCommit)>,
    pending: Option<(SaeCommit, SaeKeys)>,
}

impl SaePeer {
    pub fn new(own_mac: [u8; 6], peer_mac: [u8; 6], password: &[u8]) -> Option<Self> {
        if own_mac == peer_mac || password.is_empty() {
            return None;
        }
        let mut salt = [0; 12];
        salt[..6].copy_from_slice(&own_mac.max(peer_mac));
        salt[6..].copy_from_slice(&own_mac.min(peer_mac));
        let mut pwe = [0; 65];
        let mut found = 0u8;
        for i in 1..=SAE_HP_ITERS {
            let seed = hmac_sha256(&salt, &[password, &[i]]);
            let mut x = [0; 32];
            kdf_sha256(&seed, b"SAE Hunting and Pecking", &PRIME, &mut x);
            let (candidate, valid) = p256_from_x_and_parity(&x, seed[31]);
            let mask = 0u8.wrapping_sub(valid & !found);
            for (dst, src) in pwe.iter_mut().zip(candidate) {
                *dst ^= (*dst ^ src) & mask;
            }
            found |= valid;
        }
        (found != 0).then_some(Self { pwe, local: None, pending: None })
    }

    /// The caller supplies independent cryptographically random 32-byte samples.
    pub fn build_commit(&mut self, random: &mut impl FnMut(&mut [u8; 32])) -> SaeCommit {
        fn sample(random: &mut impl FnMut(&mut [u8; 32])) -> [u8; 32] {
            loop {
                let mut d = [0; 32];
                random(&mut d);
                if p256_sae_scalar_valid(&d) {
                    return d;
                }
            }
        }
        loop {
            let rand = sample(random);
            let mask = sample(random);
            let scalar = p256_scalar_add_mod_n(&rand, &mask);
            if !p256_sae_scalar_valid(&scalar) {
                continue;
            }
            let point = p256_point_mul(&self.pwe, &mask).expect("valid PWE and mask");
            let negative = p256_point_neg(&point).expect("finite point");
            let commit = SaeCommit { group: SAE_GROUP_P256, scalar, element: negative[1..].try_into().unwrap() };
            self.pending = None;
            self.local = Some((rand, commit.clone()));
            return commit;
        }
    }

    pub fn handle_peer_commit(&mut self, peer: &SaeCommit) -> Result<SaeConfirm, WifiError> {
        let (rand, local) = self.local.as_ref().ok_or(WifiError::SaeFailed)?;
        if let Some((accepted, keys)) = &self.pending {
            if peer != accepted {
                return Err(WifiError::SaeFailed);
            }
            return Ok(confirm(&keys.kck, 1, local, peer));
        }
        if peer.group != SAE_GROUP_P256 || !p256_sae_scalar_valid(&peer.scalar) || peer == local {
            return Err(WifiError::SaeFailed);
        }
        let mut point = [4; 65];
        point[1..].copy_from_slice(&peer.element);
        let multiple = p256_point_mul(&self.pwe, &peer.scalar).ok_or(WifiError::SaeFailed)?;
        let sum = p256_point_add(&multiple, &point).ok_or(WifiError::SaeFailed)?;
        let shared_x = p256_ecdh(rand, &sum).ok_or(WifiError::SaeFailed)?;
        let seed = hmac_sha256(&[0; 32], &[&shared_x]);
        let context = p256_scalar_add_mod_n(&local.scalar, &peer.scalar);
        let mut material = [0; 64];
        kdf_sha256(&seed, b"SAE KCK and PMK", &context, &mut material);
        let keys = SaeKeys {
            kck: material[..32].try_into().unwrap(),
            pmk: material[32..].try_into().unwrap(),
            pmkid: context[..16].try_into().unwrap(),
        };
        let response = confirm(&keys.kck, 1, local, peer);
        self.pending = Some((peer.clone(), keys));
        Ok(response)
    }

    pub fn verify_peer_confirm(&mut self, peer: &SaeConfirm) -> Result<SaeKeys, WifiError> {
        let (_, local) = self.local.as_ref().ok_or(WifiError::SaeFailed)?;
        let (remote, keys) = self.pending.as_ref().ok_or(WifiError::SaeFailed)?;
        let expected = confirm(&keys.kck, peer.send_confirm, remote, local);
        if !constant_time_eq(&expected.confirm, &peer.confirm) {
            return Err(WifiError::SaeFailed);
        }
        let keys = *keys;
        self.local = None;
        self.pending = None;
        Ok(keys)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wifi_ccmp::hex;

    fn samples(a: u8, b: u8) -> impl FnMut(&mut [u8; 32]) {
        let mut samples = [a, b].into_iter();
        move |d| {
            *d = [0; 32];
            d[31] = samples.next().unwrap();
        }
    }

    #[test]
    fn wpa3_sae_dragonfly_p256_commit_confirm_and_wrong_password() {
        let sta = [2, 0, 0, 0, 0, 1];
        let ap = [2, 0, 0, 0, 0, 2];
        let mut alice = SaePeer::new(sta, ap, b"password").unwrap();
        let mut bob = SaePeer::new(ap, sta, b"password").unwrap();
        assert_eq!(alice.pwe, bob.pwe);
        // Independently calculated with integer modular exponentiation and affine addition.
        assert_eq!(alice.pwe[1..], hex::<64>("b3782afd596fb9424bdf46cb8af7093ae45d6839b27d0ea4c8114bc1b00bb91fab1b247e6c4c7bdd50bc2e8a34d143850036d1ea8bc04cf37944a33a4e72ed87"));
        let a = alice.build_commit(&mut samples(4, 7));
        let b = bob.build_commit(&mut samples(11, 19));
        assert_eq!(alice.handle_peer_commit(&a), Err(WifiError::SaeFailed));
        let mut bad = b.clone();
        let order = hex("ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551");
        for scalar in [
            [0; 32],
            {
                let mut one = [0; 32];
                one[31] = 1;
                one
            },
            order,
            [255; 32],
        ] {
            bad.scalar = scalar;
            assert_eq!(alice.handle_peer_commit(&bad), Err(WifiError::SaeFailed));
        }
        bad = b.clone();
        bad.element = [0; 64];
        assert_eq!(alice.handle_peer_commit(&bad), Err(WifiError::SaeFailed));
        let ac = alice.handle_peer_commit(&b).unwrap();
        let bc = bob.handle_peer_commit(&a).unwrap();
        assert_eq!(ac.confirm, hex("f71938a7528dba76a4520e5efa11567c3ee3e14f05da783077f08bb9ccfed618"));
        let mut other = SaePeer::new(ap, sta, b"wrong password").unwrap();
        let c = other.build_commit(&mut samples(11, 19));
        let wrong = other.handle_peer_commit(&a).unwrap();
        assert_eq!(alice.verify_peer_confirm(&wrong), Err(WifiError::SaeFailed));
        let keys = alice.verify_peer_confirm(&bc).unwrap();
        assert_eq!(keys, bob.verify_peer_confirm(&ac).unwrap());
        assert_eq!(keys.pmk, hex("0a61922e4b401807b884ea8c565c198acdf731b0e972f60ee4686a50193eec5d"));
        assert_eq!(keys.pmkid, [0; 16]);
        assert_eq!(alice.verify_peer_confirm(&bc), Err(WifiError::SaeFailed));
        let a = alice.build_commit(&mut samples(4, 7));
        let wrong_peer_confirm = alice.handle_peer_commit(&c).unwrap();
        assert!(other.verify_peer_confirm(&wrong_peer_confirm).is_err());
        assert_eq!(a.group, SAE_GROUP_P256);
    }
}
