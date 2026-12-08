//! Where Mail keeps its secrets and its account list.
//!
//! Tokens and the optional OAuth client secret live only in the system's
//! credential storage (the login Keychain on macOS, DPAPI-protected files on
//! Windows). `accounts.json` names the accounts and never holds a secret.
use crate::gmail::encoding::sha256_hex;
use makepad_strict_json::{obj, parse, Value};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};

pub const KEYCHAIN_SERVICE: &str = "nl.makepad.mail";

fn wipe(bytes: &mut [u8]) {
    for byte in bytes.iter_mut() {
        // SAFETY: `byte` is a valid, exclusive reference; the volatile write
        // keeps the compiler from dropping the store as dead.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// Secret bytes: zeroed when dropped, never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretBytes(Vec<u8>);

impl SecretBytes {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}
impl Drop for SecretBytes {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}
impl std::fmt::Debug for SecretBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// A secret string: zeroed when dropped, never printed.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(text: String) -> Self {
        Self(text)
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}
impl Drop for SecretString {
    fn drop(&mut self) {
        // SAFETY: zero bytes are valid UTF-8, and the string is not read again.
        wipe(unsafe { self.0.as_bytes_mut() });
    }
}
impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CredentialError {
    AccessDenied(String),
    Unavailable(String),
    Io(String),
    InvalidData(String),
}
impl std::fmt::Display for CredentialError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CredentialError::AccessDenied(text) => write!(f, "Credential storage refused access: {text}"),
            CredentialError::Unavailable(text) => f.write_str(text),
            CredentialError::Io(text) => write!(f, "Credential storage failed: {text}"),
            CredentialError::InvalidData(text) => write!(f, "Stored credentials are unreadable: {text}"),
        }
    }
}

/// One secret per account key, kept by the operating system.
pub trait CredentialStore: Send + Sync {
    fn get(&self, account: &str) -> Result<Option<SecretBytes>, CredentialError>;
    fn set(&self, account: &str, secret: &[u8]) -> Result<(), CredentialError>;
    fn delete(&self, account: &str) -> Result<(), CredentialError>;
}

/// Secrets in memory only: every unit test, and a test instance of the app.
#[derive(Default)]
pub struct MemoryCredentialStore(Mutex<HashMap<String, Vec<u8>>>);

impl MemoryCredentialStore {
    pub fn new() -> Self {
        Self::default()
    }
    fn items(&self) -> std::sync::MutexGuard<'_, HashMap<String, Vec<u8>>> {
        self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}
impl CredentialStore for MemoryCredentialStore {
    fn get(&self, account: &str) -> Result<Option<SecretBytes>, CredentialError> {
        Ok(self.items().get(account).cloned().map(SecretBytes::new))
    }
    fn set(&self, account: &str, secret: &[u8]) -> Result<(), CredentialError> {
        if let Some(mut old) = self.items().insert(account.to_owned(), secret.to_vec()) {
            wipe(&mut old);
        }
        Ok(())
    }
    fn delete(&self, account: &str) -> Result<(), CredentialError> {
        if let Some(mut old) = self.items().remove(account) {
            wipe(&mut old);
        }
        Ok(())
    }
}

/// The store of a system this app has no credential backend for yet.
pub struct UnavailableCredentialStore;

impl UnavailableCredentialStore {
    fn error() -> CredentialError {
        CredentialError::Unavailable("System credential storage is not available on this OS yet".into())
    }
}
impl CredentialStore for UnavailableCredentialStore {
    fn get(&self, _account: &str) -> Result<Option<SecretBytes>, CredentialError> {
        Err(Self::error())
    }
    fn set(&self, _account: &str, _secret: &[u8]) -> Result<(), CredentialError> {
        Err(Self::error())
    }
    fn delete(&self, _account: &str) -> Result<(), CredentialError> {
        Err(Self::error())
    }
}

/// The system's credential storage. A test instance (an absolute
/// `MAKEPAD_TEST_HOME`) keeps its secrets in memory, so it never reads or
/// writes the person's own.
pub fn default_credential_store() -> Arc<dyn CredentialStore> {
    if std::env::var_os("MAKEPAD_TEST_HOME").is_some_and(|home| PathBuf::from(home).is_absolute()) {
        return Arc::new(MemoryCredentialStore::new());
    }
    #[cfg(target_os = "macos")]
    {
        Arc::new(MacosKeychainStore::new())
    }
    #[cfg(target_os = "windows")]
    {
        match makepad_widgets::makepad_platform::home::app_data_dir("mail") {
            Some(dir) => Arc::new(WindowsDpapiStore::new(dir.join("vault"))),
            None => Arc::new(UnavailableCredentialStore),
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        Arc::new(UnavailableCredentialStore)
    }
}

#[cfg(target_os = "macos")]
pub use keychain::MacosKeychainStore;

/// Generic passwords in the user's login Keychain, through Security.framework.
#[cfg(target_os = "macos")]
mod keychain {
    use super::{CredentialError, CredentialStore, SecretBytes, KEYCHAIN_SERVICE};
    use std::ffi::c_void;

    type CFTypeRef = *const c_void;
    type OSStatus = i32;

    /// `CFDictionaryKeyCallBacks` / `CFDictionaryValueCallBacks`: only their
    /// addresses are used.
    #[repr(C)]
    struct CallBacks {
        _private: [u8; 0],
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFBooleanTrue: CFTypeRef;
        static kCFTypeDictionaryKeyCallBacks: CallBacks;
        static kCFTypeDictionaryValueCallBacks: CallBacks;
        fn CFDictionaryCreate(
            allocator: CFTypeRef,
            keys: *const CFTypeRef,
            values: *const CFTypeRef,
            count: isize,
            key_callbacks: *const c_void,
            value_callbacks: *const c_void,
        ) -> CFTypeRef;
        fn CFDataCreate(allocator: CFTypeRef, bytes: *const u8, length: isize) -> CFTypeRef;
        fn CFDataGetLength(data: CFTypeRef) -> isize;
        fn CFDataGetBytePtr(data: CFTypeRef) -> *const u8;
        fn CFStringCreateWithBytes(
            allocator: CFTypeRef,
            bytes: *const u8,
            length: isize,
            encoding: u32,
            external: bool,
        ) -> CFTypeRef;
        fn CFRelease(value: CFTypeRef);
    }

    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        static kSecClass: CFTypeRef;
        static kSecClassGenericPassword: CFTypeRef;
        static kSecAttrService: CFTypeRef;
        static kSecAttrAccount: CFTypeRef;
        static kSecAttrLabel: CFTypeRef;
        static kSecValueData: CFTypeRef;
        static kSecReturnData: CFTypeRef;
        static kSecMatchLimit: CFTypeRef;
        static kSecMatchLimitOne: CFTypeRef;
        fn SecItemAdd(attributes: CFTypeRef, result: *mut CFTypeRef) -> OSStatus;
        fn SecItemCopyMatching(query: CFTypeRef, result: *mut CFTypeRef) -> OSStatus;
        fn SecItemUpdate(query: CFTypeRef, attributes: CFTypeRef) -> OSStatus;
        fn SecItemDelete(query: CFTypeRef) -> OSStatus;
    }

    const UTF8: u32 = 0x0800_0100;
    const SUCCESS: OSStatus = 0;
    const ITEM_NOT_FOUND: OSStatus = -25300;
    const DUPLICATE_ITEM: OSStatus = -25299;
    const AUTH_FAILED: OSStatus = -25293;
    const USER_CANCELED: OSStatus = -128;
    const INTERACTION_NOT_ALLOWED: OSStatus = -25308;

    /// One owned CoreFoundation object, released on drop.
    struct CfOwned(CFTypeRef);
    impl Drop for CfOwned {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: the object came from a Create/Copy call and is released once.
                unsafe { CFRelease(self.0) };
            }
        }
    }

    fn owned(value: CFTypeRef) -> Result<CfOwned, CredentialError> {
        if value.is_null() {
            Err(CredentialError::Io("the Keychain request could not be built".into()))
        } else {
            Ok(CfOwned(value))
        }
    }
    fn string(text: &str) -> Result<CfOwned, CredentialError> {
        // SAFETY: the pointer and length describe `text`, which CoreFoundation copies.
        owned(unsafe {
            CFStringCreateWithBytes(std::ptr::null(), text.as_ptr(), text.len() as isize, UTF8, false)
        })
    }
    fn data(bytes: &[u8]) -> Result<CfOwned, CredentialError> {
        // SAFETY: the pointer and length describe `bytes`, which CoreFoundation copies.
        owned(unsafe { CFDataCreate(std::ptr::null(), bytes.as_ptr(), bytes.len() as isize) })
    }
    /// A dictionary that retains its keys and values.
    fn dictionary(pairs: &[(CFTypeRef, CFTypeRef)]) -> Result<CfOwned, CredentialError> {
        let keys: Vec<CFTypeRef> = pairs.iter().map(|pair| pair.0).collect();
        let values: Vec<CFTypeRef> = pairs.iter().map(|pair| pair.1).collect();
        // SAFETY: both arrays hold `pairs.len()` live CoreFoundation objects, and
        // the callback tables are the framework's own, passed by address.
        owned(unsafe {
            CFDictionaryCreate(
                std::ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                pairs.len() as isize,
                &raw const kCFTypeDictionaryKeyCallBacks as *const c_void,
                &raw const kCFTypeDictionaryValueCallBacks as *const c_void,
            )
        })
    }
    fn failure(status: OSStatus) -> CredentialError {
        match status {
            AUTH_FAILED | USER_CANCELED | INTERACTION_NOT_ALLOWED => {
                CredentialError::AccessDenied(format!("the Keychain denied the request ({status})"))
            }
            _ => CredentialError::Io(format!("Keychain error {status}")),
        }
    }

    pub struct MacosKeychainStore {
        service: String,
    }

    impl MacosKeychainStore {
        pub fn new() -> Self {
            Self { service: KEYCHAIN_SERVICE.into() }
        }
    }
    impl Default for MacosKeychainStore {
        fn default() -> Self {
            Self::new()
        }
    }

    impl CredentialStore for MacosKeychainStore {
        fn get(&self, account: &str) -> Result<Option<SecretBytes>, CredentialError> {
            let (service, account) = (string(&self.service)?, string(account)?);
            // SAFETY: the `kSec*` and `kCFBooleanTrue` globals are immutable
            // object references the frameworks set up before any code runs.
            let query = unsafe {
                dictionary(&[
                    (kSecClass, kSecClassGenericPassword),
                    (kSecAttrService, service.0),
                    (kSecAttrAccount, account.0),
                    (kSecReturnData, kCFBooleanTrue),
                    (kSecMatchLimit, kSecMatchLimitOne),
                ])?
            };
            let mut result: CFTypeRef = std::ptr::null();
            // SAFETY: `query` is a live dictionary and `result` a valid out pointer.
            let status = unsafe { SecItemCopyMatching(query.0, &mut result) };
            let result = CfOwned(result);
            match status {
                SUCCESS if !result.0.is_null() => {
                    // SAFETY: with `kSecReturnData` the result is a CFData we own.
                    let bytes = unsafe {
                        let length = CFDataGetLength(result.0).max(0) as usize;
                        let pointer = CFDataGetBytePtr(result.0);
                        if pointer.is_null() || length == 0 {
                            Vec::new()
                        } else {
                            std::slice::from_raw_parts(pointer, length).to_vec()
                        }
                    };
                    Ok(Some(SecretBytes::new(bytes)))
                }
                SUCCESS | ITEM_NOT_FOUND => Ok(None),
                status => Err(failure(status)),
            }
        }

        fn set(&self, account: &str, secret: &[u8]) -> Result<(), CredentialError> {
            let (service, account) = (string(&self.service)?, string(account)?);
            let (label, value) = (string("Makepad Mail")?, data(secret)?);
            // SAFETY: as in `get`; every value is a live CoreFoundation object.
            let (query, changes, full) = unsafe {
                (
                    dictionary(&[
                        (kSecClass, kSecClassGenericPassword),
                        (kSecAttrService, service.0),
                        (kSecAttrAccount, account.0),
                    ])?,
                    dictionary(&[(kSecValueData, value.0), (kSecAttrLabel, label.0)])?,
                    dictionary(&[
                        (kSecClass, kSecClassGenericPassword),
                        (kSecAttrService, service.0),
                        (kSecAttrAccount, account.0),
                        (kSecAttrLabel, label.0),
                        (kSecValueData, value.0),
                    ])?,
                )
            };
            // SAFETY: the dictionaries are live for each call.
            let mut status = unsafe { SecItemUpdate(query.0, changes.0) };
            if status == ITEM_NOT_FOUND {
                status = unsafe { SecItemAdd(full.0, std::ptr::null_mut()) };
                if status == DUPLICATE_ITEM {
                    // Another writer added it in between: update that item once.
                    status = unsafe { SecItemUpdate(query.0, changes.0) };
                }
            }
            if status == SUCCESS {
                Ok(())
            } else {
                Err(failure(status))
            }
        }

        fn delete(&self, account: &str) -> Result<(), CredentialError> {
            let (service, account) = (string(&self.service)?, string(account)?);
            // SAFETY: as in `get`.
            let query = unsafe {
                dictionary(&[
                    (kSecClass, kSecClassGenericPassword),
                    (kSecAttrService, service.0),
                    (kSecAttrAccount, account.0),
                ])?
            };
            // SAFETY: `query` is a live dictionary.
            match unsafe { SecItemDelete(query.0) } {
                SUCCESS | ITEM_NOT_FOUND => Ok(()),
                status => Err(failure(status)),
            }
        }
    }
}

/// One DPAPI-protected file per account key, bound to the Windows user.
/// Built for tests elsewhere too, where the protection is the file's mode.
#[cfg(any(target_os = "windows", test))]
pub struct WindowsDpapiStore {
    dir: PathBuf,
}

#[cfg(any(target_os = "windows", test))]
impl WindowsDpapiStore {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }
    fn path(&self, account: &str) -> PathBuf {
        self.dir.join(format!("{}.bin", sha256_hex(account.as_bytes())))
    }
    fn purpose(account: &str) -> String {
        format!("{KEYCHAIN_SERVICE}:{account}")
    }
}

#[cfg(any(target_os = "windows", test))]
impl CredentialStore for WindowsDpapiStore {
    fn get(&self, account: &str) -> Result<Option<SecretBytes>, CredentialError> {
        let protected = match std::fs::read(self.path(account)) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(CredentialError::Io(error.to_string())),
        };
        makepad_network::at_rest::unprotect_at_rest(&Self::purpose(account), &protected)
            .map(|bytes| Some(SecretBytes::new(bytes)))
            .map_err(|error| CredentialError::InvalidData(error.to_string()))
    }
    fn set(&self, account: &str, secret: &[u8]) -> Result<(), CredentialError> {
        let io = |error: std::io::Error| CredentialError::Io(error.to_string());
        let (protected, _) =
            makepad_network::at_rest::protect_at_rest(&Self::purpose(account), secret).map_err(io)?;
        private_dir(&self.dir).map_err(CredentialError::Io)?;
        write_private_atomic(&self.path(account), &protected).map_err(CredentialError::Io)
    }
    fn delete(&self, account: &str) -> Result<(), CredentialError> {
        match std::fs::remove_file(self.path(account)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(CredentialError::Io(error.to_string())),
        }
    }
}

/// Create `dir` for this user only and keep it out of backups.
pub(crate) fn private_dir(dir: &std::path::Path) -> Result<(), String> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.recursive(true).create(dir).map_err(|e| e.to_string())?;
    if !dir.symlink_metadata().map_err(|e| e.to_string())?.is_dir() {
        return Err("Private storage must be a directory".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(|e| e.to_string())?;
    }
    // A volume without the backup mark still holds the files safely.
    let _ = makepad_network::at_rest::exclude_from_backups(dir);
    Ok(())
}

/// Write `bytes` beside `path` with owner-only access, then rename over it.
pub(crate) fn write_private_atomic(path: &std::path::Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let base = path.file_name().ok_or("Invalid file name")?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let (temporary, mut file) = loop {
        let mut name = base.to_owned();
        name.push(format!(".tmp.{}.{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let temporary = path.with_file_name(name);
        match options.open(&temporary) {
            Ok(file) => break (temporary, file),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.to_string()),
        }
    };
    let result = (|| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result.map_err(|e| e.to_string())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedAccount {
    pub email: String,
    pub client_id: String,
    pub has_client_secret: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountsConfig {
    pub active_account: Option<String>,
    pub accounts: Vec<SavedAccount>,
}

impl AccountsConfig {
    /// The saved account to open at start.
    pub fn active(&self) -> Option<&SavedAccount> {
        let email = self.active_account.as_deref()?;
        self.accounts.iter().find(|account| account.email.eq_ignore_ascii_case(email))
    }
    /// Add or replace `account` and make it the active one.
    pub fn upsert_active(&mut self, account: SavedAccount) {
        self.accounts.retain(|saved| !saved.email.eq_ignore_ascii_case(&account.email));
        self.active_account = Some(account.email.clone());
        self.accounts.push(account);
    }
    pub fn remove(&mut self, email: &str) {
        self.accounts.retain(|saved| !saved.email.eq_ignore_ascii_case(email));
        if self.active_account.as_deref().is_some_and(|active| active.eq_ignore_ascii_case(email)) {
            self.active_account = self.accounts.first().map(|account| account.email.clone());
        }
    }
}

/// `accounts.json`: which accounts exist. Never a token or a client secret.
pub struct AccountConfigStore {
    path: PathBuf,
}

impl AccountConfigStore {
    pub fn default_path() -> Result<PathBuf, String> {
        makepad_widgets::makepad_platform::home::app_data_dir("mail")
            .map(|dir| dir.join("accounts.json"))
            .ok_or_else(|| "This system names no folder for Mail's settings".to_string())
    }
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }
    pub fn load(&self) -> Result<AccountsConfig, String> {
        let bytes = match std::fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(AccountsConfig::default()),
            Err(error) => return Err(format!("Cannot read the account list: {error}")),
        };
        let value = parse(&bytes).map_err(|error| format!("The account list is damaged: {error}"))?;
        if value.get("version").and_then(Value::as_i64) != Some(1) {
            return Err("The account list has an unknown version".into());
        }
        let mut accounts = Vec::new();
        for item in value.get("accounts").and_then(Value::as_arr).ok_or("The account list is damaged")? {
            let field = |key: &str| item.get(key).and_then(Value::as_str).filter(|text| !text.is_empty());
            let (Some(email), Some(client_id)) = (field("email"), field("client_id")) else {
                return Err("The account list is damaged".into());
            };
            accounts.push(SavedAccount {
                email: email.to_owned(),
                client_id: client_id.to_owned(),
                has_client_secret: item.get("has_client_secret").and_then(Value::as_bool).unwrap_or(false),
            });
        }
        let active_account = value.get("active_account").and_then(Value::as_str).map(str::to_owned);
        Ok(AccountsConfig { active_account, accounts })
    }
    pub fn save(&self, config: &AccountsConfig) -> Result<(), String> {
        let json = obj(vec![
            ("version", Value::Int(1)),
            (
                "active_account",
                config.active_account.clone().map_or(Value::Null, Value::Str),
            ),
            (
                "accounts",
                Value::Arr(
                    config
                        .accounts
                        .iter()
                        .map(|account| {
                            obj(vec![
                                ("email", Value::Str(account.email.clone())),
                                ("client_id", Value::Str(account.client_id.clone())),
                                ("has_client_secret", Value::Bool(account.has_client_secret)),
                            ])
                        })
                        .collect(),
                ),
            ),
        ])
        .to_json();
        private_dir(self.path.parent().ok_or("Invalid account list path")?)?;
        write_private_atomic(&self.path, json.as_bytes())
    }
    /// The search cache of one account, beside the account list.
    pub fn cache_path_for(&self, email: &str) -> PathBuf {
        let name = &sha256_hex(email.trim().to_lowercase().as_bytes())[..16];
        self.path
            .parent()
            .unwrap_or(std::path::Path::new("."))
            .join("cache")
            .join(format!("gmail-{name}.sqlite3"))
    }
    /// One account's local drafts and contacts, beside its search cache.
    /// Nothing in it is ever written back to the mail server.
    pub fn local_db_path_for(&self, email: &str) -> PathBuf {
        self.cache_path_for(email).with_file_name(format!(
            "local-{}.sqlite3",
            &sha256_hex(email.trim().to_lowercase().as_bytes())[..16]
        ))
    }
    /// One account's AI scanner state: its sheets' queues, the envelopes it
    /// has read and the skip rules it has learned, beside the search cache.
    pub fn ai_scan_db_path_for(&self, email: &str) -> PathBuf {
        self.cache_path_for(email).with_file_name(format!(
            "ai-scan-{}.sqlite3",
            &sha256_hex(email.trim().to_lowercase().as_bytes())[..16]
        ))
    }
    /// Where the scanner keeps one account's downloaded attachments.
    pub fn attachment_cache_dir_for(&self, email: &str) -> PathBuf {
        self.cache_path_for(email)
            .with_file_name("attachments")
            .join(&sha256_hex(email.trim().to_lowercase().as_bytes())[..16])
    }
    /// Where the scanner writes its spreadsheets, beside the account list.
    pub fn mailboxes_dir(&self) -> PathBuf {
        self.path.parent().unwrap_or(std::path::Path::new(".")).join("mailboxes")
    }
    /// Where the bookkeeping workbooks are kept, beside the account list.
    pub fn bookkeeping_dir(&self) -> PathBuf {
        self.path.parent().unwrap_or(std::path::Path::new(".")).join("bookkeeping")
    }
}

/// `gmail:tokens:<lower-case email>`
pub fn token_store_key(email: &str) -> String {
    format!("gmail:tokens:{}", email.trim().to_lowercase())
}

/// `gmail:client-secret:<sha256 hex of the client id>`
pub fn client_secret_store_key(client_id: &str) -> String {
    format!("gmail:client-secret:{}", sha256_hex(client_id.as_bytes()))
}

/// The OAuth client from `MAKEPAD_GMAIL_CLIENT_ID` and
/// `MAKEPAD_GMAIL_CLIENT_SECRET`. Neither is ever written to disk or a log.
pub fn env_client_credentials() -> (Option<String>, Option<SecretString>) {
    let read = |key: &str| {
        std::env::var(key)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    (
        read("MAKEPAD_GMAIL_CLIENT_ID"),
        read("MAKEPAD_GMAIL_CLIENT_SECRET").map(SecretString::new),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gmail::testutil::TempDir;

    #[test]
    fn secret_debug_is_redacted() {
        let secret = SecretString::new("top-secret".into());
        let shown = format!("{secret:?}");
        assert!(!shown.contains("top-secret"));
        assert_eq!(shown, "[REDACTED]");
        assert_eq!(format!("{:?}", SecretBytes::new(b"top-secret".to_vec())), "[REDACTED]");
        assert_eq!(secret.as_str(), "top-secret", "the value stays readable to its owner");
        let wrapped = format!("{:?}", Some(secret));
        assert_eq!(wrapped, "Some([REDACTED])", "redaction holds inside other values");
    }

    fn round_trip(store: &dyn CredentialStore) {
        assert_eq!(store.get("gmail:tokens:a@x.test").unwrap(), None, "empty at first");
        store.set("gmail:tokens:a@x.test", b"one").unwrap();
        assert_eq!(store.get("gmail:tokens:a@x.test").unwrap().unwrap().as_bytes(), b"one");
        store.set("gmail:tokens:a@x.test", b"two-longer").unwrap();
        assert_eq!(
            store.get("gmail:tokens:a@x.test").unwrap().unwrap().as_bytes(),
            b"two-longer",
            "a second set overwrites"
        );
        assert_eq!(store.get("gmail:tokens:b@x.test").unwrap(), None, "accounts are separate");
        store.delete("gmail:tokens:a@x.test").unwrap();
        assert_eq!(store.get("gmail:tokens:a@x.test").unwrap(), None, "deleted");
        store.delete("gmail:tokens:a@x.test").unwrap();
    }

    #[test]
    fn memory_store_upsert_get_delete_round_trip() {
        round_trip(&MemoryCredentialStore::new());
        // The file vault follows the same contract (its protection is DPAPI on Windows).
        let dir = TempDir::new("vault");
        round_trip(&WindowsDpapiStore::new(dir.path().join("vault")));
        assert!(matches!(
            UnavailableCredentialStore.get("x"),
            Err(CredentialError::Unavailable(_))
        ));
    }

    #[test]
    fn account_config_round_trip_never_writes_secrets() {
        let dir = TempDir::new("accounts");
        let store = AccountConfigStore::new(dir.path().join("mail").join("accounts.json"));
        assert_eq!(store.load().unwrap(), AccountsConfig::default(), "a missing file is an empty list");
        let mut config = AccountsConfig::default();
        config.upsert_active(SavedAccount {
            email: "user@gmail.com".into(),
            client_id: "123456.apps.googleusercontent.com".into(),
            has_client_secret: true,
        });
        store.save(&config).unwrap();
        assert_eq!(store.load().unwrap(), config, "reloads identically");
        assert_eq!(store.load().unwrap().active().map(|a| a.email.as_str()), Some("user@gmail.com"));
        std::thread::scope(|scope| {
            let writers = (0..8).map(|_| scope.spawn(|| store.save(&config))).collect::<Vec<_>>();
            for writer in writers { writer.join().unwrap().unwrap(); }
        });
        assert_eq!(store.load().unwrap(), config, "concurrent atomic replacements leave a complete file");
        let raw = std::fs::read_to_string(dir.path().join("mail").join("accounts.json")).unwrap();
        for key in ["\"refresh_token\"", "\"access_token\"", "\"client_secret\""] {
            assert!(!raw.contains(key), "{key} must never be written: {raw}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir.path().join("mail").join("accounts.json")), 0o600);
            assert_eq!(mode(&dir.path().join("mail")), 0o700);
        }
        let cache = store.cache_path_for("User@Gmail.com");
        assert_eq!(cache, store.cache_path_for("user@gmail.com"), "one cache per account");
        assert!(!cache.to_string_lossy().contains("user"), "the address is not in the file name");
        assert_eq!(store.bookkeeping_dir(), dir.path().join("mail").join("bookkeeping"), "the workbooks are kept beside the account list");
        config.remove("USER@gmail.com");
        assert_eq!(config, AccountsConfig::default(), "removing the last account clears the active one");
        std::fs::write(dir.path().join("mail").join("accounts.json"), b"{\"version\":1,").unwrap();
        assert!(store.load().is_err(), "malformed JSON is an error");
        std::fs::write(dir.path().join("mail").join("accounts.json"), b"{\"version\":2,\"accounts\":[]}").unwrap();
        assert!(store.load().is_err(), "an unknown version is an error");
        assert_eq!(token_store_key(" User@Gmail.com "), "gmail:tokens:user@gmail.com");
        assert!(client_secret_store_key("abc").starts_with("gmail:client-secret:ba7816bf"));
    }
}
