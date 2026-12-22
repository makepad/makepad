//! Profile keys are established before any database, including history, opens.
//! Never replace a missing OS secret with a new key or retry a failed open in plaintext.
//!
//! `profile.key` in the profile's folder is a record: its first byte says where the key is.
//! 1: the OS keychain, by a random account name. 2: here, sealed to the user (Windows).
//! 3: here, as it is, where the OS offers neither. 4: MakepadOS's vault (`/secrets`), a file
//! under a random name.
#![forbid(unsafe_code)]

use makepad_widgets::log;
use makepad_widgets::makepad_platform::makepad_network as network;
use makepad_web_net::storage::paged;
use std::io::{self, Write};
use std::path::Path;

pub(super) trait KeyProvider {
    fn key(&self, root: &Path) -> io::Result<[u8; 32]>;
}

pub(super) struct SystemKeys;

/// MakepadOS's vault: authenticated and encrypted, it opens only while the person has it
/// unlocked. Its lock is its access control; it keeps no file modes.
const SECRETS: Option<&str> = if cfg!(makepad_os) { Some("/secrets/makepad-browser") } else { None };

fn invalid() -> io::Error { io::Error::other("profile key is unavailable or malformed") }

fn hex(bytes: &[u8]) -> String { bytes.iter().map(|b| format!("{b:02x}")).collect() }

/// Keys in a vault folder, each a file named by a random id that the profile's record holds.
mod secrets_dir {
    use super::*;

    fn path(dir: &Path, id: &[u8]) -> io::Result<std::path::PathBuf> {
        if id.len() != 16 { return Err(invalid()); }
        Ok(dir.join(format!("{}.key", hex(id))))
    }

    pub(super) fn read(dir: &Path, id: &[u8]) -> io::Result<[u8; 32]> {
        std::fs::read(path(dir, id)?)?.try_into().map_err(|_| invalid())
    }

    /// The new key's id. Fails, leaving nothing behind, where the vault is locked or absent.
    pub(super) fn store(dir: &Path, key: &[u8; 32]) -> io::Result<[u8; 16]> {
        let mut id = [0; 16];
        network::os_random(&mut id)?;
        let path = path(dir, &id)?;
        std::fs::create_dir_all(dir)?;
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&path)?;
        let written = file.write_all(key).and_then(|()| file.sync_all());
        drop(file);
        let stored = written.and_then(|()| if read(dir, &id)? == *key { Ok(id) } else { Err(invalid()) });
        if stored.is_err() { let _ = std::fs::remove_file(&path); }
        stored
    }

    pub(super) fn remove(dir: &Path, id: &[u8]) {
        if let Ok(path) = path(dir, id) { let _ = std::fs::remove_file(path); }
    }
}

#[cfg(any(target_os = "macos", all(target_os = "linux", not(makepad_os))))]
mod vault {
    use super::*;
    use std::process::{Command, Stdio};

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
    fn key(&self, root: &Path) -> io::Result<[u8; 32]> { stored_key(root, SECRETS.map(Path::new)) }
}

const PURPOSE: &str = "org.makepad.browser.profile.v1";

/// The key of the profile in `root`, made at its first open. `secrets`: the OS's vault folder.
fn stored_key(root: &Path, secrets: Option<&Path>) -> io::Result<[u8; 32]> {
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
                #[cfg(any(target_os = "linux", makepad_os, test))]
                Some((3, bytes)) => bytes.try_into().map_err(|_| invalid()),
                // A locked vault fails here: the profile waits for it, it never gets a new key.
                Some((4, id)) => secrets_dir::read(secrets.ok_or_else(invalid)?, id),
                _ => Err(invalid()),
            };
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }

    if paged::ProfileEncryption::required(root)? { return Err(invalid()); }
    let mut key = [0; 32];
    network::os_random(&mut key)?;
    let record = new_record(&key, secrets)?;
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    // Never truncate the winning key in a simultaneous first launch.
    let published = options.open(path).and_then(|mut file| {
        file.write_all(&record)?;
        file.sync_all()?;
        #[cfg(unix)]
        std::fs::File::open(root)?.sync_all()?;
        Ok(key)
    });
    if let (Err(_), Some(dir), Some((4, id))) = (&published, secrets, record.split_first()) { secrets_dir::remove(dir, id); }
    published
}

/// The record of a new key, kept where the OS keeps secrets.
fn new_record(key: &[u8; 32], secrets: Option<&Path>) -> io::Result<Vec<u8>> {
    if let Some(dir) = secrets {
        return Ok(match secrets_dir::store(dir, key) {
            Ok(id) => [&[4][..], &id].concat(),
            Err(err) => {
                // A vault that is locked or not set up still leaves a profile that persists,
                // in the folder only this user can enter, as on Linux without a keyring.
                log!("browser: no unlocked vault at {} ({err}), the profile key stays in the profile", dir.display());
                [&[3][..], key].concat()
            }
        });
    }
    #[cfg(any(target_os = "macos", all(target_os = "linux", not(makepad_os))))]
    if vault::available() { return Ok([&[1][..], &vault::store(key)?].concat()); }
    if network::at_rest_protection() == network::Protection::OsBound {
        return Ok([&[2][..], &network::protect_at_rest(PURPOSE, key)?.0].concat());
    }
    if cfg!(all(target_os = "linux", not(makepad_os))) { return Ok([&[3][..], key].concat()); }
    Err(io::Error::new(io::ErrorKind::Unsupported, "no profile keystore on this platform"))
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

    /// The keys a MakepadOS profile keeps in its vault, in a test's own folder.
    struct VaultKeys(std::path::PathBuf);

    impl KeyProvider for VaultKeys {
        fn key(&self, root: &Path) -> io::Result<[u8; 32]> { stored_key(root, Some(&self.0)) }
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn a_vault_key_keeps_the_profile_and_a_locked_vault_never_mints_another() {
        let profile = TestProfile::new("vault-key");
        let secrets = TestProfile::new("vault-key-secrets");
        let (root, keys) = (&profile.dir, VaultKeys(secrets.dir.clone()));
        assert!(stored_key(&root.join("missing"), Some(&secrets.dir)).is_err());
        assert_eq!(std::fs::read_dir(&secrets.dir).unwrap().count(), 0, "a key no profile names is not kept");

        let url = Url::parse("https://store.example/").unwrap();
        let needle = "vault_cookie_value_5150";
        for pass in 0..2 {
            let _guard = open(root, &keys).expect("a profile with an unlocked vault is never memory-only");
            let jar = SharedCookieJar::load_or_create(root.join("cookies.json"));
            if pass == 0 {
                assert!(jar.lock().unwrap().set_cookie(&url, &format!("sid={needle}; Secure; Max-Age=3600")));
                jar.flush_if_dirty().unwrap();
            }
            assert_eq!(jar.lock().unwrap().cookie_header(&url), format!("sid={needle}"), "pass {pass}");
        }
        let record = std::fs::read(root.join("profile.key")).unwrap();
        assert_eq!((record[0], record.len()), (4, 17), "the profile names its key, it does not hold it");
        let stored: Vec<_> = std::fs::read_dir(&secrets.dir).unwrap().map(|e| e.unwrap().path()).collect();
        assert_eq!(stored.len(), 1);
        let key = std::fs::read(&stored[0]).unwrap();
        assert_eq!(key.len(), 32);
        let mut files = 0;
        assert_eq!(scan(root, &key, &mut files) + scan(root, needle.as_bytes(), &mut files), 0, "no key or cookie in the clear");
        #[cfg(unix)]
        assert_eq!((mode(root), mode(&root.join("profile.key"))), (0o700, 0o600));

        // Locked: the profile waits for the vault. No new key, no key file, the record unchanged.
        let locked = secrets.dir.with_extension("locked");
        std::fs::rename(&secrets.dir, &locked).unwrap();
        assert!(open(root, &keys).is_err());
        assert_eq!(std::fs::read(root.join("profile.key")).unwrap(), record);
        std::fs::rename(&locked, &secrets.dir).unwrap();
        assert_eq!(keys.key(root).unwrap()[..], key[..], "unlocked again, the same key");
    }

    #[test]
    fn without_an_unlocked_vault_the_key_stays_in_the_private_profile() {
        let profile = TestProfile::new("vault-absent");
        let root = &profile.dir;
        super::super::private_dir(root).unwrap();
        // A vault that cannot be entered, as `/secrets` before it is unlocked.
        std::fs::write(root.join("blocked"), []).unwrap();
        let blocked = VaultKeys(root.join("blocked").join("makepad-browser"));
        let key = blocked.key(root).unwrap();
        assert_eq!(std::fs::read(root.join("profile.key")).unwrap(), [&[3][..], &key].concat());
        #[cfg(unix)]
        assert_eq!(mode(&root.join("profile.key")), 0o600, "only this user reads the key");
        assert_eq!(blocked.key(root).unwrap(), key, "the profile reopens with its key");
        let later = TestProfile::new("vault-absent-secrets");
        assert_eq!(VaultKeys(later.dir.clone()).key(root).unwrap(), key, "a vault unlocked later changes nothing");
        assert!(!later.dir.exists());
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
