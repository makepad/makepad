//! The pairing URI a device shows as a QR code:
//! `makepad-scope://pair?h=makepad-scope-a4f2.local&p=5560&c=482917&fp=a1b2c3d4e5f60718`.

use crate::{lower_hex, PairError};

const MAX_URI_BYTES: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairUri {
    /// Names the application: `"makepad-scope"`.
    pub scheme: String,
    /// A host name or IPv4 address.
    pub host: String,
    pub port: u16,
    pub pin: [u8; 6],
    /// The first 16 to 64 hex digits of the server certificate's SHA-256, lowercase.
    pub fp_prefix: String,
}

impl PairUri {
    pub fn encode(&self) -> Result<String, PairError> {
        let text = format!(
            "{}://pair?h={}&p={}&c={}&fp={}",
            self.scheme,
            self.host,
            self.port,
            String::from_utf8_lossy(&self.pin),
            self.fp_prefix
        );
        // Reading it back applies every rule to every field.
        if Self::parse(&text)? != *self {
            return Err(PairError::BadUri);
        }
        Ok(text)
    }

    pub fn parse(text: &str) -> Result<Self, PairError> {
        if text.len() > MAX_URI_BYTES {
            return Err(PairError::BadUri);
        }
        let (scheme, rest) = text.split_once("://").ok_or(PairError::BadUri)?;
        let scheme_ok = scheme.starts_with(|c: char| c.is_ascii_lowercase())
            && scheme.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"+-.".contains(&b));
        let query = rest.strip_prefix("pair?").ok_or(PairError::BadUri)?;
        let (mut host, mut port, mut pin, mut fp) = (None, None, None, None);
        for part in query.split('&') {
            let (key, value) = part.split_once('=').ok_or(PairError::BadUri)?;
            let slot = match key {
                "h" => &mut host,
                "p" => &mut port,
                "c" => &mut pin,
                "fp" => &mut fp,
                _ => return Err(PairError::BadUri),
            };
            if slot.replace(value).is_some() {
                return Err(PairError::BadUri);
            }
        }
        let (Some(host), Some(port), Some(pin), Some(fp)) = (host, port, pin, fp) else {
            return Err(PairError::BadUri);
        };
        let host_ok = !host.is_empty()
            && host.len() <= 253
            && host.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b));
        if !scheme_ok || !host_ok || !port.bytes().all(|b| b.is_ascii_digit()) {
            return Err(PairError::BadUri);
        }
        let port = port.parse().ok().filter(|p| *p != 0).ok_or(PairError::BadUri)?;
        let pin: [u8; 6] = pin.as_bytes().try_into().map_err(|_| PairError::BadPin)?;
        if !pin.iter().all(u8::is_ascii_digit) {
            return Err(PairError::BadPin);
        }
        Ok(Self {
            scheme: scheme.to_string(),
            host: host.to_string(),
            port,
            pin,
            fp_prefix: lower_hex(fp, 16..=64).ok_or(PairError::BadFingerprint)?,
        })
    }

    /// Whether the certificate a connection presents is the one the URI names. Check it
    /// before sending a PIN proof over that connection.
    pub fn matches_cert(&self, cert_sha256_hex: &str) -> bool {
        lower_hex(cert_sha256_hex, 64..=64).is_some_and(|cert| cert.starts_with(&self.fp_prefix))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const URI: &str = "makepad-scope://pair?h=makepad-scope-a4f2.local&p=5560&c=482917&fp=a1b2c3d4e5f60718";

    #[test]
    fn round_trip_and_strict_rejection() {
        let uri = PairUri::parse(URI).unwrap();
        assert_eq!((uri.host.as_str(), uri.port, &uri.pin), ("makepad-scope-a4f2.local", 5560, b"482917"));
        assert_eq!(uri.encode().unwrap(), URI);
        assert!(uri.matches_cert(&format!("A1B2C3D4E5F60718{}", "0".repeat(48))));
        assert!(!uri.matches_cert(&"0".repeat(64)) && !uri.matches_cert("a1b2c3d4e5f60718"));

        for (from, to) in [
            ("p=5560", "p=0"),
            ("p=5560", "p=65536"),
            ("p=5560", "p=+80"),
            ("c=482917", "c=48291"),
            ("c=482917", "c=48291x"),
            ("fp=a1b2", "fp=g1b2"),
            ("fp=a1b2c3d4e5f60718", "fp=a1b2"),
            ("h=makepad", "h=mak\npad"),
            ("&p=5560", ""),
            ("&p=5560", "&p=5560&p=5560"),
            ("&p=5560", "&p=5560&x=1"),
            ("pair?", "join?"),
            ("makepad-scope:", "Makepad:"),
        ] {
            assert!(PairUri::parse(&URI.replace(from, to)).is_err(), "{to}");
        }
        let long = URI.replace("h=makepad", &format!("h={}", "a".repeat(200)));
        assert_eq!(PairUri::parse(&long), Err(PairError::BadUri));
        // A field cannot smuggle in another one.
        let smuggled = PairUri { host: "a&p=1".to_string(), ..uri };
        assert!(smuggled.encode().is_err());
    }
}
