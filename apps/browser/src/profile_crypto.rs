//! Profile keys are established before any database, including history, opens.
//! Never replace a missing OS secret with a new key or retry a failed open in plaintext.
#![forbid(unsafe_code)]

use makepad_widgets::makepad_platform::makepad_network as network;
use makepad_web_net::storage::paged;
use std::io::{self, Write};
use std::path::Path;

pub(super) trait KeyProvider {
    fn key(&self, root: &Path) -> io::Result<[u8; 32]>;
}

pub(super) struct SystemKeys;

fn invalid() -> io::Error { io::Error::other("profile key is unavailable or malformed") }

#[cfg(any(target_os = "macos", all(target_os = "linux", not(makepad_os))))]
mod vault {
    use super::*;
    use std::process::{Command, Stdio};

    fn hex(bytes: &[u8]) -> String { bytes.iter().map(|b| format!("{b:02x}")).collect() }

    #[cfg(target_os = "macos")]
    pub(super) fn available() -> bool { true }

    #[cfg(target_os = "linux")]
    pub(super) fn available() -> bool {
        Path::new("/usr/bin/secret-tool").is_file() && std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some()
    }

    fn lookup(account: &str) -> io::Result<[u8; 32]> {
        #[cfg(target_os = "macos")]
        let output = Command::new("/usr/bin/security")
            .args(["find-generic-password", "-s", "org.makepad.browser", "-a", account, "-w"]).output()?;
        #[cfg(target_os = "linux")]
        let output = Command::new("/usr/bin/secret-tool")
            .args(["lookup", "application", "org.makepad.browser", "profile", account]).output()?;
        if !output.status.success() { return Err(invalid()); }
        let text = std::str::from_utf8(&output.stdout).map_err(|_| invalid())?.trim();
        if text.len() != 64 || !text.is_ascii() { return Err(invalid()); }
        let mut key = [0; 32];
        for (i, byte) in key.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&text[i * 2..][..2], 16).map_err(|_| invalid())?;
        }
        Ok(key)
    }

    pub(super) fn read(id: &[u8]) -> io::Result<[u8; 32]> {
        if id.len() != 16 { return Err(invalid()); }
        lookup(&hex(id))
    }

    pub(super) fn store(key: &[u8; 32]) -> io::Result<Vec<u8>> {
        let mut id = [0; 16];
        network::os_random(&mut id)?;
        let account = hex(&id);
        // Only hex reaches the interactive parser. Keep key bytes out of argv.
        #[cfg(target_os = "macos")]
        let (mut command, input) = {
            let mut command = Command::new("/usr/bin/security");
            command.arg("-i");
            (command, format!("add-generic-password -s org.makepad.browser -a {account} -w {}\n", hex(key)))
        };
        #[cfg(target_os = "linux")]
        let (mut command, input) = {
            let mut command = Command::new("/usr/bin/secret-tool");
            command.args(["store", "--label=Makepad Browser", "application", "org.makepad.browser", "profile", &account]);
            (command, hex(key))
        };
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
        let sent = child.stdin.take().ok_or_else(invalid)?.write_all(input.as_bytes());
        let status = child.wait()?;
        sent?;
        if !status.success() || lookup(&account)? != *key { return Err(invalid()); }
        Ok(id.to_vec())
    }
}

impl KeyProvider for SystemKeys {
    fn key(&self, root: &Path) -> io::Result<[u8; 32]> {
        const PURPOSE: &str = "org.makepad.browser.profile.v1";
        let path = root.join("profile.key");
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                if !meta.is_file() { return Err(invalid()); }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if meta.permissions().mode() & 0o077 != 0 { return Err(invalid()); }
                }
                let record = std::fs::read(path)?;
                return match record.split_first() {
                    #[cfg(any(target_os = "macos", all(target_os = "linux", not(makepad_os))))]
                    Some((1, id)) => vault::read(id),
                    Some((2, sealed)) if network::at_rest_protection() == network::Protection::OsBound =>
                        network::unprotect_at_rest(PURPOSE, sealed)?.try_into().map_err(|_| invalid()),
                    #[cfg(all(target_os = "linux", not(makepad_os)))]
                    Some((3, bytes)) => bytes.try_into().map_err(|_| invalid()),
                    _ => Err(invalid()),
                };
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }

        if paged::ProfileEncryption::required(root)? { return Err(invalid()); }
        let mut key = [0; 32];
        network::os_random(&mut key)?;
        let mut record = Vec::new();
        #[cfg(any(target_os = "macos", all(target_os = "linux", not(makepad_os))))]
        if vault::available() {
            record.push(1);
            record.extend(vault::store(&key)?);
        }
        if record.is_empty() {
            if network::at_rest_protection() == network::Protection::OsBound {
                record.push(2);
                record.extend(network::protect_at_rest(PURPOSE, &key)?.0);
            } else if cfg!(all(target_os = "linux", not(makepad_os))) {
                record.push(3);
                record.extend(key);
            } else {
                return Err(io::Error::new(io::ErrorKind::Unsupported, "no profile keystore on this platform"));
            }
        }
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        // Never truncate the winning key in a simultaneous first launch.
        let mut file = options.open(path)?;
        file.write_all(&record)?;
        file.sync_all()?;
        #[cfg(unix)]
        std::fs::File::open(root)?.sync_all()?;
        Ok(key)
    }
}

pub(super) fn open(root: &Path, provider: &impl KeyProvider) -> io::Result<paged::ProfileEncryption> {
    match std::fs::symlink_metadata(root) {
        Ok(meta) if !meta.is_dir() => return Err(invalid()),
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    super::private_dir(root)?;
    paged::enable_encryption(root, provider.key(root)?)
}

#[cfg(test)]
pub(super) struct TestKey(pub [u8; 32]);

#[cfg(test)]
impl KeyProvider for TestKey {
    fn key(&self, _: &Path) -> io::Result<[u8; 32]> { Ok(self.0) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persist::TestProfile;
    use makepad_web_net::{SharedCookieJar, Url};

    fn scan(root: &Path, needle: &[u8], files: &mut usize) -> usize {
        std::fs::read_dir(root).unwrap().map(|entry| {
            let path = entry.unwrap().path();
            if path.is_dir() { return scan(&path, needle, files); }
            *files += 1;
            std::fs::read(path).unwrap().windows(needle.len()).filter(|w| *w == needle).count()
        }).sum()
    }

    #[test]
    fn malformed_key_is_never_replaced() {
        let profile = TestProfile::new("invalid-key");
        super::super::private_dir(&profile.dir).unwrap();
        let key = profile.dir.join("profile.key");
        std::fs::write(&key, b"damaged").unwrap();
        assert!(SystemKeys.key(&profile.dir).is_err());
        assert_eq!(std::fs::read(key).unwrap(), b"damaged");
    }

    #[test]
    fn migrate_existing_cookie_database_before_network_open() {
        let profile = TestProfile::new("cookie-upgrade");
        let root = &profile.dir;
        let path = root.join("cookies.json");
        let url = Url::parse("https://store.example/").unwrap();
        let needle = "existing_private_cookie_16728";
        let cookie = format!("sid={needle}");
        let mut files = 0;
        {
            let jar = SharedCookieJar::load_or_create(path.clone());
            assert!(jar.lock().unwrap().set_cookie(&url, &format!("{cookie}; Secure; Max-Age=3600")));
            jar.flush_if_dirty().unwrap();
        }
        assert!(scan(root, needle.as_bytes(), &mut files) > 0, "positive plaintext control");
        // Interrupt the multi-store upgrade after sealing the cookie DB and
        // before publishing the profile marker. No reader may open it yet.
        let idb = root.join("idb");
        std::fs::create_dir(&idb).unwrap();
        let obstruction = idb.join("p");
        std::fs::write(&obstruction, []).unwrap();
        assert!(open(root, &TestKey([0x42; 32])).is_err());
        assert!(paged::ProfileEncryption::required(root).unwrap());
        assert!(paged::StdFs::new(root).is_err());
        assert_eq!(scan(root, needle.as_bytes(), &mut files), 0);
        std::fs::remove_file(obstruction).unwrap();
        let guard = open(root, &TestKey([0x42; 32])).unwrap();
        let jar = SharedCookieJar::load_or_create(path);
        assert_eq!(jar.lock().unwrap().cookie_header(&url), cookie);
        drop((jar, guard));
        assert_eq!(scan(root, needle.as_bytes(), &mut files), 0);
        assert!(SystemKeys.key(root).is_err(), "losing the locator cannot mint another key");
        assert!(!root.join("profile.key").exists());
    }

    #[test]
    fn encrypted_cookie_round_trip_and_raw_disk_scan() {
        let profile = TestProfile::new("encrypted-cookie");
        let root = &profile.dir;
        let key = TestKey([0x42; 32]);
        let url = Url::parse("https://store.example/").unwrap();
        let needle = "unique_cookie_value_7362504";
        let cookie = format!("sid={needle}");
        let mut cookies_verified = 0;
        let mut files = 0;
        let mut plaintext_cookie_hits = 0;
        for pass in 0..2 {
            let _guard = open(root, &key).unwrap();
            let jar = SharedCookieJar::load_or_create(root.join("cookies.json"));
            if pass == 0 {
                assert!(jar.lock().unwrap().set_cookie(&url, &format!("{cookie}; Secure; HttpOnly; Max-Age=3600")));
                jar.flush_if_dirty().unwrap();
                assert!(!jar.persistence_failed());
            }
            assert_eq!(jar.lock().unwrap().cookie_header(&url), cookie);
            cookies_verified += 1;
            drop(jar);
            plaintext_cookie_hits += scan(root, needle.as_bytes(), &mut files);
        }
        assert!(files > 2);
        assert!(open(root, &TestKey([0x43; 32])).is_err());
        assert_eq!(plaintext_cookie_hits, 0);
        assert_eq!(cookies_verified, 2);
    }
}
