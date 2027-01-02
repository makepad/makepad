//! Authenticated files below /secrets. Lock order is OPERATION, then FS or a
//! file's bytes. No other filesystem needs OPERATION. All cached plaintext,
//! including files retained by open descriptors, is revoked before a lock returns.
use super::*;
use makepad_os_core::{
    abi::{BOOT_FLAG_EXTERNAL_MEDIA, BOOT_FLAG_UNSIGNED_BOOT},
    aead::{wipe_bytes, SecretKey},
    hal::HalError,
    kdf::{hmac_sha256, Argon2Params},
    store_crypto::*,
    tpm2::*,
};

const ROOT: &[u8] = b"/secrets";
const PBKDF2_ROUNDS: u32 = 600_000;
static OPERATION: Lock<()> = Lock::new(());
struct Active {
    session: VaultSession,
    nonce_key: Option<SecretKey>,
    writes: u64,
}

impl Active {
    fn nonce_key(&mut self) -> Result<&SecretKey, i32> {
        if self.nonce_key.is_none() {
            let mut seed = random()?;
            self.nonce_key = Some(SecretKey::from_bytes(seed));
            wipe_bytes(&mut seed);
        }
        Ok(self.nonce_key.as_ref().unwrap())
    }

    fn next_nonce(&mut self) -> Result<[u8; 24], i32> {
        // Fresh PAL bytes plus a unique input to the session PRF. A short read
        // or repeated PAL output still permits a dirty file to be sealed on lock.
        let mut input = [0; 32];
        self.writes += 1;
        input[..8].copy_from_slice(&self.writes.to_le_bytes());
        (pal().getrandom)(input[8..].as_mut_ptr(), 24);
        let mut key = self.nonce_key()?.to_bytes();
        let digest = hmac_sha256(&key, &input);
        wipe_bytes(&mut key);
        Ok(digest[..24].try_into().unwrap())
    }
}

static SESSION: Lock<Option<Active>> = Lock::new(None);
// Only authenticated envelopes survive a failed lock-time commit. A later
// flush, lock or unlock retries them before the vault can serve another writer.
static PENDING: Lock<BTreeMap<Vec<u8>, Vec<u8>>> = Lock::new(BTreeMap::new());
// Odd while unlocked. A directory stream may outlive both lock and unlock.
static EPOCH: AtomicU64 = AtomicU64::new(0);
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

// A read-only unlock needs no entropy. Acquire the nonce key before accepting dirty plaintext.
pub(super) fn prepare_write() -> Result<(), i32> {
    SESSION.lock().as_mut().ok_or(EACCES)?.nonce_key().map(|_| ())
}

pub(super) fn contains(path: &[u8]) -> bool { path == ROOT || path.starts_with(b"/secrets/") }
pub(super) fn hidden(path: &[u8]) -> bool {
    path == VAULT_HEADER_KEY || path.starts_with(b"/secrets/.vault_hdr/")
}
pub(super) fn epoch(path: &[u8]) -> Option<u64> {
    contains(path).then(|| EPOCH.load(Ordering::Acquire))
}
pub(super) fn current_epoch(value: u64) -> bool {
    value & 1 != 0 && value == EPOCH.load(Ordering::Acquire)
}
pub(super) fn serialize(path: &[u8]) -> Option<impl Drop> { contains(path).then(|| OPERATION.lock()) }
pub(super) fn access(path: &[u8]) -> Result<Option<impl Drop>, i32> {
    let guard = serialize(path);
    if guard.is_some() && (EPOCH.load(Ordering::Acquire) & 1 == 0 || hidden(path)) { return Err(EACCES); }
    Ok(guard)
}
pub(super) fn fd_access(file: &OpenFile) -> Result<Option<impl Drop>, i32> {
    let guard = access(&file.path)?;
    if guard.is_some() && matches!(&file.node, Node::Ram(f) if !f.persist.load(Ordering::Acquire)) {
        return Err(EACCES);
    }
    Ok(guard)
}

// Never let Vec truncate or reallocate live secret bytes into the allocator's free list.
pub(super) fn resize(path: &[u8], bytes: &mut Vec<u8>, len: usize) -> Result<(), i32> {
    if contains(path) {
        if len > u32::MAX as usize - SECRET_OVERHEAD { return Err(ENOSPC); }
        if len < bytes.len() { wipe_bytes(&mut bytes[len..]); }
        if len > bytes.capacity() {
            let mut next = Vec::with_capacity(len.max(bytes.capacity().saturating_mul(2)));
            next.extend_from_slice(bytes);
            wipe_bytes(bytes);
            *bytes = next;
        }
    }
    bytes.resize(len, 0);
    Ok(())
}

pub(super) fn revoke(removed: Option<RamNode>) {
    if let Some(RamNode::File(file)) = removed {
        file.persist.store(false, Ordering::Release);
        wipe_bytes(&mut file.bytes.lock());
    }
}

fn get(key: &[u8], out: &mut [u8]) -> Result<usize, i32> {
    let n = (pal().store_get)(key.as_ptr(), key.len(), out.as_mut_ptr(), out.len());
    usize::try_from(n).map_err(|_| if n == -i64::from(ENOENT) { ENOENT } else { EIO })
}

fn header() -> Result<VaultHeader, i32> {
    let mut raw = [0; VaultHeader::ENCODED_LEN];
    if get(VAULT_HEADER_KEY, &mut raw)? != raw.len() { return Err(EIO); }
    VaultHeader::decode(&raw).map_err(|_| EIO)
}

fn save_header(header: &VaultHeader) -> Result<(), i32> {
    let mut raw = [0; VaultHeader::ENCODED_LEN];
    header.encode(&mut raw).map_err(|_| EIO)?;
    persist_put(VAULT_HEADER_KEY, &raw)
}

fn tx(cmd: &[u8], rsp: &mut [u8]) -> Result<usize, HalError> {
    let n = (pal().tpm_transceive)(cmd.as_ptr(), cmd.len(), rsp.as_mut_ptr(), rsp.len());
    usize::try_from(n).map_err(|_| if n == -ENODEV { HalError::NotFound } else { HalError::Io })
}

fn with_srk<T>(op: impl FnOnce(u32) -> Result<T, HalError>) -> Result<T, i32> {
    let errno = |e| if e == HalError::NotFound { ENODEV } else { EIO };
    let handle = tpm2_create_srk(&mut tx).map_err(errno)?;
    let result = op(handle);
    tpm2_flush_context(&mut tx, handle).map_err(errno)?;
    result.map_err(errno)
}

// PAL v7 permits timer-based getrandom on machines without a hardware RNG.
// Mix in independent CPU or TPM output before using it as key or nonce material.
#[cfg(all(not(test), target_arch = "x86_64"))]
fn hardware_word() -> Option<u64> {
    use core::arch::x86_64::{__cpuid, _rdrand64_step};
    if __cpuid(1).ecx & (1 << 30) == 0 { return None; }
    let mut word = 0;
    (unsafe { _rdrand64_step(&mut word) } == 1).then_some(word)
}
#[cfg(all(not(test), target_arch = "aarch64"))]
fn hardware_word() -> Option<u64> {
    // The resident image runs at EL1. RNDR reports an empty result with Z set.
    let (features, word, valid): (u64, u64, u64);
    unsafe {
        core::arch::asm!("mrs {}, ID_AA64ISAR0_EL1", out(reg) features, options(nomem, nostack, preserves_flags));
        if features >> 60 == 0 { return None; }
        core::arch::asm!("mrs {}, S3_3_C2_C4_0", "cset {}, ne", out(reg) word, out(reg) valid, options(nomem, nostack));
    }
    (valid != 0).then_some(word)
}
fn random<const N: usize>() -> Result<[u8; N], i32> {
    let mut out = [0; N];
    if (pal().getrandom)(out.as_mut_ptr(), N) != N { wipe_bytes(&mut out); return Err(EIO); }
    #[cfg(not(test))]
    for chunk in out.chunks_mut(8) {
        if let Some(word) = hardware_word() {
            for (dst, src) in chunk.iter_mut().zip(word.to_le_bytes()) { *dst ^= src; }
        } else if tpm2_get_random(&mut tx, chunk).is_err() {
            wipe_bytes(&mut out);
            return Err(EIO);
        }
    }
    Ok(out)
}

pub(super) fn lookup_record(path: &[u8]) -> Result<Option<Found>, i32> {
    if path == ROOT { return Ok(Some(Found::Dir)); }
    {
        let fs = FS.lock();
        match fs.ram.get(path) {
            Some(RamNode::File(f)) => return Ok(Some(Found::Ram(f.clone()))),
            Some(RamNode::Dir) => return Ok(Some(Found::Dir)),
            _ if fs.ram_has_below(path) => return Ok(Some(Found::Dir)),
            _ => {}
        }
    }
    if path.len() > STORE_MAX_KEY_LEN { return Err(ENAMETOOLONG); }
    let len = match get(path, &mut []) {
        Ok(len) => len,
        Err(ENOENT) => {
            let prefix = dir_prefix(path);
            let n = (pal().store_list)(prefix.as_ptr(), prefix.len(), core::ptr::NonNull::dangling().as_ptr(), 0);
            return if n < 0 { Err(EIO) } else { Ok((n > 0).then_some(Found::Dir)) };
        }
        Err(e) => return Err(e),
    };
    let plain_len = len.checked_sub(SECRET_OVERHEAD).ok_or(EIO)?;
    let mut raw = alloc::vec![0; len];
    unsafe { touch(raw.as_mut_ptr(), len) };
    if get(path, &mut raw)? != len { return Err(EIO); }
    let mut plain = alloc::vec![0; plain_len];
    SESSION.lock().as_ref().ok_or(EACCES)?.session.open_record(path, &raw, &mut plain).map_err(|_| EIO)?;
    SEQUENCE.fetch_max(u64::from_le_bytes(raw[12..20].try_into().unwrap()), Ordering::Relaxed);
    let file = RamFile::new(plain, true, false);
    FS.lock().ram.insert(path.to_vec(), RamNode::File(file.clone()));
    Ok(Some(Found::Ram(file)))
}

fn envelope(path: &[u8], bytes: &[u8]) -> Result<Vec<u8>, i32> {
    let mut session = SESSION.lock();
    let active = session.as_mut().ok_or(EACCES)?;
    let nonce = active.next_nonce()?;
    let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    let mut raw = alloc::vec![0; bytes.len().checked_add(SECRET_OVERHEAD).ok_or(EIO)?];
    active.session.seal_record(path, seq, nonce, bytes, &mut raw).map_err(|_| EIO)?;
    Ok(raw)
}

pub(super) fn seal_put(path: &[u8], bytes: &[u8]) -> Result<(), i32> {
    persist_put(path, &envelope(path, bytes)?)
}

fn retry_pending() -> Result<usize, i32> {
    let mut pending = PENDING.lock();
    let before = pending.len();
    let mut result = Ok(());
    pending.retain(|path, raw| match persist_put(path, raw) {
        Ok(()) => false,
        Err(e) => { result = result.and(Err(e)); true }
    });
    result.map(|()| before - pending.len())
}

pub(super) fn flush_pending() -> Result<usize, i32> {
    let _guard = OPERATION.lock();
    retry_pending()
}

pub(super) fn remove(path: &[u8], folder: bool) -> Result<(), i32> {
    if path == ROOT { return Err(EACCES); }
    match lookup_record(path)?.ok_or(ENOENT)? {
        Found::Dir if !folder => return Err(EISDIR),
        Found::Dir if list_dir(path).is_none_or(|entries| !entries.is_empty()) => return Err(ENOTEMPTY),
        Found::Dir => {}
        _ if folder => return Err(ENOTDIR),
        _ => persist_delete(path)?,
    }
    let removed = FS.lock().ram.remove(path);
    revoke(removed);
    Ok(())
}

pub(super) fn rename(old: &[u8], new: &[u8]) -> Result<(), i32> {
    let _guard = access(if contains(old) { old } else { new })?;
    if hidden(new) || old == ROOT || new == ROOT { return Err(EACCES); }
    if !contains(old) || !contains(new) { return Err(EXDEV); }
    let found = lookup_record(old)?.ok_or(ENOENT)?;
    if old == new { return Ok(()); }
    let Found::Ram(file) = found else { return Err(EXDEV) };
    if matches!(lookup_record(new)?, Some(Found::Dir)) { return Err(EISDIR); }
    // Sealed from a copy, so the file's lock is not held across the store's commit; the
    // copy of the plaintext is wiped before it goes back to the allocator.
    let mut bytes = file.bytes.lock().clone();
    let sealed = seal_put(new, &bytes);
    wipe_bytes(&mut bytes);
    sealed?;
    // The destination is committed even if deleting the old key fails. Evict its previous cache.
    let replaced = FS.lock().ram.remove(new);
    revoke(replaced);
    persist_delete(old)?;
    file.dirty.store(false, Ordering::Release);
    let mut fs = FS.lock();
    fs.ram.remove(old);
    fs.ram.insert(new.to_vec(), RamNode::File(file));
    Ok(())
}

fn install(session: VaultSession) -> Result<(), i32> {
    if SESSION.lock().is_none() {
        retry_pending()?;
        *SESSION.lock() = Some(Active { session, nonce_key: None, writes: 0 });
        EPOCH.fetch_add(1, Ordering::Release);
    }
    Ok(())
}
fn status(result: Result<(), i32>) -> i32 { result.map_or_else(|e| -e, |_| 0) }

// The PAL identity is fixed before the first Vault operation. Refuse even a
// header lookup, passphrase check or TPM probe on an untrusted boot.
fn check_boot(flags: u32) -> Result<(), i32> {
    // A chainloaded Apple kernel also mirrors the FDT restriction into its
    // isolated RAM store. This can only deny access, never override the PAL.
    let restricted = flags & (BOOT_FLAG_EXTERNAL_MEDIA | BOOT_FLAG_UNSIGNED_BOOT) != 0;
    #[cfg(any(test, target_arch = "aarch64"))]
    let restricted = restricted || !matches!(get(b"/sys/boot/media-flags", &mut []), Err(ENOENT));
    if restricted {
        console(b"[vault] internal Vault locked on external or unsigned boot\n");
        return Err(EACCES);
    }
    Ok(())
}

fn manage(flags: u32, operation: impl FnOnce() -> Result<(), i32>) -> i32 {
    if let Err(e) = check_boot(flags) { return -e; }
    if let Err(e) = check_fs_cap(ROOT) { return -e; }
    let _guard = OPERATION.lock();
    status(operation())
}

fn enroll(session: &VaultSession, header: &mut VaultHeader) -> Result<(), i32> {
    let slot = header.slots.iter().position(|s| s.kind == KeySlotKind::Tpm2CrbSealed)
        .or_else(|| header.slots.iter().position(|s| s.kind == KeySlotKind::Empty)).ok_or(ENOSPC)?;
    with_srk(|srk| session.set_tpm_slot(header, slot, srk, |dek, blob| tpm2_seal_dek(&mut tx, srk, dek, blob)))
}

unsafe fn passphrase<'a>(pass: *const u8, len: usize) -> Result<&'a [u8], i32> {
    if pass.is_null() || len == 0 || len > isize::MAX as usize { return Err(EINVAL); }
    Ok(core::slice::from_raw_parts(pass, len))
}

/// 0 uninitialized, 1 locked, 2 unlocked, plus bit 8 for a usable TPM transport.
#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn makepad_os_vault_status() -> i32 {
    if let Err(e) = check_boot(pal().boot_flags) { return -e; }
    if let Err(e) = check_fs_cap(ROOT) { return -e; }
    let _guard = OPERATION.lock();
    let state = if SESSION.lock().is_some() {
        2
    } else {
        match get(VAULT_HEADER_KEY, &mut []) {
            Ok(_) => 1,
            Err(ENOENT) => 0,
            Err(e) => return -e,
        }
    };
    // An empty frame reaches input validation only when the transport is present.
    state | if (pal().tpm_transceive)(core::ptr::null(), 0, core::ptr::null_mut(), 0) == -EINVAL { 0x100 } else { 0 }
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn makepad_os_vault_create(pass: *const u8, len: usize, use_argon2: u32, also_enroll_tpm: u32) -> i32 {
    manage(pal().boot_flags, || {
        let pass = passphrase(pass, len)?;
        if SESSION.lock().is_some() { return Err(EEXIST); }
        match get(VAULT_HEADER_KEY, &mut []) {
            Err(ENOENT) => {}
            Ok(_) => return Err(EEXIST),
            Err(e) => return Err(e),
        }
        // The core constructor creates an Argon2 slot. For PBKDF2 the temporary
        // slot is replaced before the first (and only) durable header write.
        let params = if use_argon2 != 0 { Argon2Params::EMBEDDED } else { Argon2Params { mem_kib: 8, iterations: 1, lanes: 1 } };
        let mut work = alloc::vec![0; params.workspace_u64_len()];
        let (id, salt, nonce) = (random()?, random()?, random()?);
        let mut dek = random()?;
        let created = VaultSession::create_with_passphrase(VaultCipher::XChaCha20Poly1305, id, dek, pass, salt, nonce, params, &mut work);
        wipe_bytes(&mut dek);
        let (session, mut header) = created.map_err(|_| EIO)?;
        if use_argon2 == 0 {
            session.set_pbkdf2_passphrase(&mut header, 0, pass, random()?, random()?, PBKDF2_ROUNDS).map_err(|_| EIO)?;
        }
        if also_enroll_tpm != 0 { enroll(&session, &mut header)?; }
        save_header(&header)?;
        install(session)
    })
}

#[cfg_attr(not(test), no_mangle)]
pub unsafe extern "C" fn makepad_os_vault_unlock_passphrase(pass: *const u8, len: usize) -> i32 {
    manage(pal().boot_flags, || {
        let pass = passphrase(pass, len)?;
        let header = header()?;
        let mut words = 0;
        // Slot costs come from unauthenticated media. Bound work by the profiles this mount supports.
        for s in &header.slots {
            match s.kind {
                KeySlotKind::Argon2idPassphrase => {
                    let p = Argon2Params { mem_kib: s.param0, iterations: s.param1, lanes: s.param2 };
                    if p.mem_kib > Argon2Params::WORKSTATION.mem_kib || p.iterations > Argon2Params::WORKSTATION.iterations
                        || p.lanes == 0 || p.lanes > p.mem_kib / 8 { return Err(EIO); }
                    words = words.max(p.workspace_u64_len());
                }
                KeySlotKind::Pbkdf2Passphrase if s.param0 > PBKDF2_ROUNDS => return Err(EIO),
                _ => {}
            }
        }
        let session = VaultSession::unlock_passphrase(&header, pass, &mut alloc::vec![0; words]).map_err(|_| EACCES)?;
        install(session)
    })
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn makepad_os_vault_unlock_tpm() -> i32 {
    manage(pal().boot_flags, || {
        let header = header()?;
        let slot = header.slots.iter().find(|s| s.kind == KeySlotKind::Tpm2CrbSealed).ok_or(ENOENT)?;
        let session = with_srk(|srk| {
            let mut dek = tpm2_unseal_dek(&mut tx, srk, &slot.tpm_blob[..usize::from(slot.tpm_blob_len)])?;
            let result = VaultSession::unlock_raw_dek(&header, dek);
            wipe_bytes(&mut dek);
            result
        })?;
        install(session)
    })
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn makepad_os_vault_enroll_tpm() -> i32 {
    manage(pal().boot_flags, || {
        let active = SESSION.lock();
        let session = active.as_ref().ok_or(EACCES)?;
        let mut header = header()?;
        enroll(&session.session, &mut header)?;
        save_header(&header)
    })
}

#[cfg_attr(not(test), no_mangle)]
pub extern "C" fn makepad_os_vault_lock() -> i32 {
    if let Err(e) = check_fs_cap(ROOT) { return -e; }
    lock_for_exit()
}

pub(crate) fn lock_for_exit() -> i32 {
    let _guard = OPERATION.lock();
    if SESSION.lock().is_none() { return status(retry_pending().map(|_| ())); }
    EPOCH.fetch_add(1, Ordering::Release);
    let prefix = dir_prefix(ROOT);
    let files: Vec<_> = FS.lock().ram.range(prefix.clone()..)
        .map(|(path, _)| path).take_while(|path| path.starts_with(&prefix)).cloned().collect();
    let mut result = Ok(());
    for path in files {
        let removed = FS.lock().ram.remove(&path);
        if let Some(RamNode::File(file)) = &removed {
            if file.dirty.load(Ordering::Acquire) {
                // The file's lock covers the sealing only, not the store's commit.
                let sealed = {
                    let bytes = file.bytes.lock();
                    envelope(&path, &bytes)
                };
                let commit = sealed.and_then(|raw| {
                    persist_put(&path, &raw).inspect_err(|_| { PENDING.lock().insert(path, raw); })
                });
                result = result.and(commit);
            }
        }
        revoke(removed);
    }
    *SESSION.lock() = None;
    status(result)
}

#[cfg(all(test, feature = "self-tests"))]
#[test]
fn vault_checks_boot_before_any_key_operation() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(64);
    for flags in [BOOT_FLAG_EXTERNAL_MEDIA, BOOT_FLAG_UNSIGNED_BOOT,
        BOOT_FLAG_EXTERNAL_MEDIA | BOOT_FLAG_UNSIGNED_BOOT] {
        assert_eq!(manage(flags, || panic!("attempted key access")), -EACCES);
    }
    assert_eq!(manage(0, || Ok(())), 0);
    assert_eq!(makepad_os_vault_unlock_tpm(), -ENOENT);
    persist_put(b"/sys/boot/media-flags", &BOOT_FLAG_EXTERNAL_MEDIA.to_le_bytes()).unwrap();
    assert_eq!(makepad_os_vault_unlock_tpm(), -EACCES);
    let pass = b"vault test";
    assert_eq!(unsafe { makepad_os_vault_unlock_passphrase(pass.as_ptr(), pass.len()) }, -EACCES);
    assert_eq!(makepad_os_vault_enroll_tpm(), -EACCES);
    assert_eq!(makepad_os_vault_status(), -EACCES);
}

#[cfg(all(test, feature = "self-tests"))]
#[test]
fn vault_fs_fail_closed_when_locked_and_wipe_on_lock() {
    let _serial = test_env::TEST_SERIAL.lock().unwrap();
    test_env::install_fresh_store(64);
    let pass = b"vault test";
    let key = b"/secrets/test";
    let path = c"/secrets/test".as_ptr();
    let tmp = c"/secrets/.tmp-new".as_ptr();
    let hdr = c"/secrets/.vault_hdr".as_ptr();
    let secret = b"confidential bytes";
    let mut readback = [0; 18];
    let mut st = core::mem::MaybeUninit::uninit();
    let denied = |code| { assert_eq!(code, -1); assert_eq!(test_env::last_errno(), EACCES); };
    unsafe {
        assert_eq!(makepad_os_vault_status(), 0);
        denied(open(path, O_CREAT | O_RDWR, 0));
        denied(stat64(path, st.as_mut_ptr()));
        assert!(opendir(c"/secrets".as_ptr()).is_null());
        assert_eq!(test_env::last_errno(), EACCES);
        denied(unlink(path));
        denied(super::rename(path, tmp));
        assert_eq!(makepad_os_vault_create(pass.as_ptr(), pass.len(), 1, 1), -ENODEV);
        assert_eq!(makepad_os_vault_status(), 0, "failed enrollment must not publish a header");
        assert_eq!(makepad_os_vault_create(pass.as_ptr(), pass.len(), 1, 0), 0);
        assert_eq!(makepad_os_vault_status(), 2);
        denied(open(hdr, O_TRUNC | O_RDWR, 0));
        denied(unlink(hdr));
        assert_eq!(makepad_os_vault_enroll_tpm(), -ENODEV);
        let fd = open(tmp, O_CREAT | O_RDWR, 0);
        assert!(fd >= 0);
        assert_eq!(write(fd, secret.as_ptr().cast(), secret.len()), secret.len() as isize);
        assert_eq!(super::rename(tmp, path), 0);
        assert_eq!(pwrite64(fd, secret.as_ptr().cast(), secret.len(), 0), secret.len() as isize);
        assert_eq!(fsync(fd), 0);
        assert_eq!(flush_persistent_cache(), Ok(0));
        assert_eq!(super::rename(path, c"/cache/test".as_ptr()), -1);
        assert_eq!(test_env::last_errno(), EXDEV);
        assert!(stored_value(b"/secrets/.tmp-new").is_none());
        let sealed = stored_value(key).unwrap();
        assert!(sealed.starts_with(&SECRET_MAGIC));
        assert!(!sealed.windows(secret.len()).any(|s| s == secret));
        let cached = match FS.lock().ram.get(key.as_slice()).unwrap() {
            RamNode::File(f) => f.clone(), _ => panic!("missing cached file"),
        };
        let dir = opendir(c"/secrets".as_ptr());
        assert!(!dir.is_null());
        let entry = readdir64(dir);
        assert!(!entry.is_null());
        assert_eq!(core::ffi::CStr::from_ptr((*entry).name.as_ptr().cast()), c"test");
        assert!(readdir64(dir).is_null());
        rewinddir(dir);
        let dir_fd = open(c"/secrets".as_ptr(), O_DIRECTORY, 0);
        assert!(dir_fd >= 0);
        assert_eq!(fsync(dir_fd), 0);
        // Keep the renamed descriptor open and dirty. Lock must flush its new path and wipe its bytes.
        assert_eq!(pwrite64(fd, secret.as_ptr().cast(), secret.len(), 0), secret.len() as isize);
        assert_eq!(makepad_os_vault_lock(), 0);
        assert_eq!(makepad_os_vault_status(), 1);
        denied(fsync(fd));
        denied(fsync(dir_fd));
        denied(fdatasync(dir_fd));
        assert_eq!(close(dir_fd), 0);
        assert_eq!(lseek64(fd, 0, 2), -1);
        assert_eq!(test_env::last_errno(), EACCES);
        assert!(cached.bytes.lock().iter().all(|&b| b == 0));
        assert!(!FS.lock().ram.contains_key(key.as_slice()));
        assert!(readdir64(dir).is_null());
        assert_eq!(test_env::last_errno(), EACCES);
        assert_eq!(write(fd, secret.as_ptr().cast(), secret.len()), -1);
        assert_eq!(test_env::last_errno(), EACCES);
        let latest = stored_value(key).unwrap();
        assert_ne!(&sealed[20..44], &latest[20..44], "fresh nonce on flush");
        denied(open(path, 0, 0));
        assert_eq!(makepad_os_vault_unlock_passphrase(b"wrong".as_ptr(), 5), -EACCES);
        assert_eq!(makepad_os_vault_unlock_passphrase(pass.as_ptr(), pass.len()), 0);
        assert_eq!(pread64(fd, readback.as_mut_ptr().cast(), readback.len(), 0), -1);
        assert_eq!(test_env::last_errno(), EACCES);
        denied(ftruncate64(fd, 100));
        assert!(readdir64(dir).is_null());
        assert_eq!(closedir(dir), 0);
        assert_eq!(close(fd), 0);
        let fresh = open(path, 0, 0);
        assert!(fresh >= 0);
        assert_eq!(read(fresh, readback.as_mut_ptr().cast(), readback.len()), secret.len() as isize);
        assert_eq!(&readback, secret);
        assert_eq!(super::unlink(path), 0);
        assert!(stored_value(key).is_none());
        assert_eq!(close(fresh), 0);
        // A full store still locks and revokes. Only ciphertext waits for retry.
        let filler = alloc::vec![0; 32 * STORE_BLOCK_SIZE];
        persist_put(b"/cache/filler", &filler).unwrap();
        let writer = open(path, O_CREAT | O_RDWR, 0);
        assert!(writer >= 0);
        assert_eq!(ftruncate64(writer, filler.len() as i64), 0);
        assert_eq!(pwrite64(writer, secret.as_ptr().cast(), secret.len(), 0), secret.len() as isize);
        assert_eq!(makepad_os_vault_lock(), -ENOSPC);
        denied(open(path, 0, 0));
        assert_eq!(makepad_os_vault_status(), 1);
        assert_eq!(close(writer), 0);
        assert!(stored_value(key).is_none());
        persist_delete(b"/cache/filler").unwrap();
        assert_eq!(flush_persistent_cache(), Ok(1));
        assert_eq!(makepad_os_vault_unlock_passphrase(pass.as_ptr(), pass.len()), 0);
        let recovered = open(path, 0, 0);
        assert!(recovered >= 0);
        readback.fill(0);
        assert_eq!(read(recovered, readback.as_mut_ptr().cast(), readback.len()), secret.len() as isize);
        assert_eq!(&readback, secret);
        assert_eq!(close(recovered), 0);
        invalidate_ram_path("/secrets/test");
        let mut tampered = latest;
        *tampered.last_mut().unwrap() ^= 1;
        persist_put(key, &tampered).unwrap();
        assert_eq!(open(path, O_CREAT | O_TRUNC | O_RDWR, 0), -1);
        assert_eq!(test_env::last_errno(), EIO);
        assert_eq!(stored_value(key).unwrap(), tampered);
        assert_eq!(makepad_os_vault_lock(), 0);
    }
}
