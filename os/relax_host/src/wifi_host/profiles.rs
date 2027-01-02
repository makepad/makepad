//! The saved networks in `/etc/wifi/profiles.conf`. Passphrases go to that file and to the key
//! derivation, and into no message.
use std::fmt::{self, Debug, Write};

/// A passphrase, or the lack of one that marks an open network.
#[derive(Clone, PartialEq, Eq)]
pub struct Passphrase(Vec<u8>);

impl Passphrase {
    /// `None` when no WPA network takes it. A 64-digit raw key is not one.
    pub fn new(text: &[u8]) -> Option<Self> {
        ((8..=63).contains(&text.len()) && !text.contains(&0)).then(|| Self(text.to_vec()))
    }
    pub fn bytes(&self) -> &[u8] {
        &self.0
    }
}

impl Debug for Passphrase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Passphrase(..)")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    pub ssid: Vec<u8>,
    pub passphrase: Option<Passphrase>,
    /// It connected with WPA3 once. An access point of its name that offers less is not trusted.
    pub wpa3: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Profiles(Vec<Profile>);

const HEADER: &str = "# Saved Wi-Fi networks: open|wpa2|wpa3, name, passphrase. Percent-encoded.\n";

fn encode(out: &mut String, bytes: &[u8]) {
    for &b in bytes {
        if b.is_ascii_alphanumeric() || b"-_.".contains(&b) {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02x}");
        }
    }
}

fn decode(text: &str) -> Option<Vec<u8>> {
    let mut bytes = text.bytes();
    let mut out = Vec::new();
    while let Some(b) = bytes.next() {
        out.push(match b {
            b'%' => {
                let digit = |b: Option<u8>| char::from(b?).to_digit(16);
                (digit(bytes.next())? << 4 | digit(bytes.next())?) as u8
            }
            b if b.is_ascii_alphanumeric() || b"-_.".contains(&b) => b,
            _ => return None,
        });
    }
    Some(out)
}

fn line(text: &str) -> Option<Profile> {
    let mut fields = text.split(' ');
    let (kind, ssid) = (fields.next()?, decode(fields.next()?)?);
    let passphrase = match kind {
        "open" => None,
        "wpa2" | "wpa3" => Some(Passphrase::new(&decode(fields.next()?)?)?),
        _ => return None,
    };
    (fields.next().is_none() && (1..=32).contains(&ssid.len())).then_some(Profile { ssid, passphrase, wpa3: kind == "wpa3" })
}

impl Profiles {
    /// The networks of a file, and the numbers of the lines that are none.
    pub fn parse(file: &[u8]) -> (Self, Vec<usize>) {
        let (mut profiles, mut bad) = (Self::default(), Vec::new());
        for (i, text) in file.split(|&b| b == b'\n').enumerate() {
            if text.is_empty() || text[0] == b'#' { continue; }
            match std::str::from_utf8(text).ok().and_then(line) {
                Some(p) if profiles.get(&p.ssid).is_none() => profiles.0.push(p),
                _ => bad.push(i + 1),
            }
        }
        (profiles, bad)
    }

    pub fn file(&self) -> String {
        let mut out = String::from(HEADER);
        for p in &self.0 {
            out.push_str(match (&p.passphrase, p.wpa3) {
                (None, _) => "open ",
                (Some(_), false) => "wpa2 ",
                (Some(_), true) => "wpa3 ",
            });
            encode(&mut out, &p.ssid);
            if let Some(passphrase) = &p.passphrase {
                out.push(' ');
                encode(&mut out, passphrase.bytes());
            }
            out.push('\n');
        }
        out
    }

    pub fn get(&self, ssid: &[u8]) -> Option<&Profile> {
        self.0.iter().find(|p| p.ssid == ssid)
    }
    pub fn iter(&self) -> impl Iterator<Item = &Profile> {
        self.0.iter()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether this changed anything.
    pub fn save(&mut self, profile: Profile) -> bool {
        match self.0.iter_mut().find(|p| p.ssid == profile.ssid) {
            Some(old) if *old == profile => return false,
            Some(old) => *old = profile,
            None => self.0.push(profile),
        }
        true
    }
    pub fn forget(&mut self, ssid: &[u8]) -> bool {
        let before = self.0.len();
        self.0.retain(|p| p.ssid != ssid);
        self.0.len() != before
    }
}

#[test]
fn profiles_survive_their_file_and_stay_out_of_messages() {
    let secret = "pass phrase%\u{e9}\n#1";
    let mut profiles = Profiles::default();
    let saved = |ssid: &[u8], text: Option<&str>, wpa3| Profile {
        ssid: ssid.to_vec(),
        passphrase: text.map(|t| Passphrase::new(t.as_bytes()).unwrap()),
        wpa3,
    };
    for p in [saved(b"Home net", Some(secret), false), saved(&[0xff, b' ', b'\n'], Some("12345678"), true), saved(b"Cafe", None, false)] {
        assert!(profiles.save(p.clone()));
        assert!(!profiles.save(p));
    }
    let file = profiles.file();
    assert_eq!(file.lines().count(), 4);
    assert_eq!(Profiles::parse(file.as_bytes()), (profiles.clone(), vec![]));
    let shown = format!("{profiles:?}");
    assert!(!shown.contains("phrase%") && !shown.contains("12345678") && !shown.contains("49, 50, 51"));

    let damaged = format!("{file}wpa2 short 1234567\nwpa2 none\nopen a b\nwep x 12345678\nopen %zz\nopen Cafe\nwpa2 x y z\n\nopen  \n");
    assert_eq!(Profiles::parse(damaged.as_bytes()), (profiles.clone(), vec![5, 6, 7, 8, 9, 10, 11, 13]));
    assert!(profiles.forget(b"Cafe") && !profiles.forget(b"Cafe"));
    assert_eq!(profiles.iter().count(), 2);
    assert!(Passphrase::new(b"1234567").is_none() && Passphrase::new(&[b'a'; 64]).is_none());
}
