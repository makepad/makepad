//! TLS server on the system OpenSSL (libssl/libcrypto, already linked for
//! the client side). P-256 keys through the EC_KEY API, which OpenSSL 3
//! still exports.

use std::ffi::{c_char, c_int, c_long, c_uint, c_void, CStr};
use std::io;
use std::net::TcpStream;
use std::time::Instant;
use crate::tls::ServerKey;
use std::ptr;

use crate::backend::linux::socket_stream::{
    init_openssl, ERR_error_string_n, ERR_get_error, SSL_CTX_free, SSL_CTX_new,
    configure_groups_and_suites, ECDSA_SUITES, SSL_CTX_ctrl, NativeEngine, SSL_CTX, SSL_METHOD,
};
use crate::tls::x509;

#[cfg_attr(not(feature = "makepados"), link(name = "ssl"))]
#[cfg_attr(not(feature = "makepados"), link(name = "crypto"))]
extern "C" {
    fn EVP_CIPHER_CTX_new() -> *mut c_void;
    fn EVP_CIPHER_CTX_free(ctx: *mut c_void);
    fn EVP_aes_128_ecb() -> *const c_void;
    fn EVP_aes_256_ecb() -> *const c_void;
    fn EVP_EncryptInit_ex(ctx: *mut c_void, cipher: *const c_void, engine: *mut c_void, key: *const u8, iv: *const u8) -> c_int;
    fn EVP_CIPHER_CTX_set_padding(ctx: *mut c_void, padding: c_int) -> c_int;
    fn EVP_EncryptUpdate(ctx: *mut c_void, out: *mut u8, written: *mut c_int, input: *const u8, len: c_int) -> c_int;

    fn TLS_server_method() -> *const SSL_METHOD;
    fn SSL_CTX_use_certificate_ASN1(ctx: *mut SSL_CTX, len: c_int, der: *const u8) -> c_int;
    fn SSL_CTX_use_PrivateKey_ASN1(kind: c_int, ctx: *mut SSL_CTX, der: *const u8, len: c_long) -> c_int;
    fn SSL_CTX_check_private_key(ctx: *const SSL_CTX) -> c_int;

    fn EC_KEY_new_by_curve_name(nid: c_int) -> *mut c_void;
    fn EC_KEY_generate_key(key: *mut c_void) -> c_int;
    fn EC_KEY_free(key: *mut c_void);
    fn EC_KEY_get0_private_key(key: *const c_void) -> *const c_void;
    fn EC_KEY_get0_public_key(key: *const c_void) -> *const c_void;
    fn EC_KEY_get0_group(key: *const c_void) -> *const c_void;
    fn EC_POINT_new(group: *const c_void) -> *mut c_void;
    fn EC_POINT_free(point: *mut c_void);
    fn EC_POINT_oct2point(group: *const c_void, point: *mut c_void, buf: *const u8, len: usize, ctx: *mut c_void) -> c_int;
    fn EC_POINT_is_on_curve(group: *const c_void, point: *const c_void, ctx: *mut c_void) -> c_int;
    fn ECDH_compute_key(
        out: *mut u8,
        out_len: usize,
        peer: *const c_void,
        key: *const c_void,
        kdf: Option<unsafe extern "C" fn(*const c_void, usize, *mut c_void, *mut usize) -> *mut c_void>,
    ) -> c_int;
    fn EC_POINT_point2oct(
        group: *const c_void,
        point: *const c_void,
        form: c_int,
        buf: *mut u8,
        len: usize,
        ctx: *mut c_void,
    ) -> usize;
    fn BN_bn2binpad(bn: *const c_void, to: *mut u8, len: c_int) -> c_int;
    fn d2i_ECPrivateKey(key: *mut *mut c_void, data: *mut *const u8, len: c_long) -> *mut c_void;
    fn ECDSA_size(key: *const c_void) -> c_int;
    fn EC_KEY_oct2key(key: *mut c_void, buf: *const u8, len: usize, ctx: *mut c_void) -> c_int;
    fn ECDSA_verify(kind: c_int, dgst: *const u8, dgst_len: c_int, sig: *const u8, sig_len: c_int, key: *mut c_void) -> c_int;
    fn ECDSA_sign(
        kind: c_int,
        dgst: *const u8,
        dgst_len: c_int,
        sig: *mut u8,
        sig_len: *mut c_uint,
        key: *mut c_void,
    ) -> c_int;

}

const NID_X9_62_PRIME256V1: c_int = 415;
const EVP_PKEY_RSA: c_int = 6;
const EVP_PKEY_EC: c_int = 408;
const POINT_CONVERSION_UNCOMPRESSED: c_int = 4;
const SSL_CTRL_SET_MIN_PROTO_VERSION: c_int = 123;
const TLS1_2_VERSION: c_long = 0x0303;
fn ssl_error(what: &str) -> io::Error {
    let code = unsafe { ERR_get_error() };
    let mut buf = [0 as c_char; 256];
    let text = if code == 0 {
        "unknown OpenSSL error".to_string()
    } else {
        unsafe {
            ERR_error_string_n(code, buf.as_mut_ptr(), buf.len());
            CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
        }
    };
    io::Error::new(io::ErrorKind::Other, format!("{what}: {text}"))
}

pub fn generate_p256() -> io::Result<[u8; 97]> {
    init_openssl()?;
    unsafe {
        let key = EC_KEY_new_by_curve_name(NID_X9_62_PRIME256V1);
        if key.is_null() || EC_KEY_generate_key(key) != 1 {
            if !key.is_null() {
                EC_KEY_free(key);
            }
            return Err(ssl_error("EC_KEY_generate_key"));
        }
        let mut out = [0u8; 97];
        let n = EC_POINT_point2oct(
            EC_KEY_get0_group(key),
            EC_KEY_get0_public_key(key),
            POINT_CONVERSION_UNCOMPRESSED,
            out.as_mut_ptr(),
            65,
            ptr::null_mut(),
        );
        let d = BN_bn2binpad(EC_KEY_get0_private_key(key), out[65..].as_mut_ptr(), 32);
        EC_KEY_free(key);
        if n != 65 || d != 32 {
            return Err(ssl_error("P-256 key export"));
        }
        Ok(out)
    }
}

fn sec1(key: &[u8; 97]) -> Vec<u8> {
    x509::sec1_private_key(&key[65..], &key[..65])
}

pub fn ecdh_p256(key: &[u8; 97], peer_point: &[u8]) -> io::Result<[u8; 32]> {
    init_openssl()?;
    let der = sec1(key);
    unsafe {
        let mut p = der.as_ptr();
        let key = d2i_ECPrivateKey(ptr::null_mut(), &mut p, der.len() as c_long);
        if key.is_null() {
            return Err(ssl_error("d2i_ECPrivateKey"));
        }
        let group = EC_KEY_get0_group(key);
        let peer = EC_POINT_new(group);
        let result = (|| {
            if peer.is_null() {
                return Err(ssl_error("EC_POINT_new"));
            }
            if EC_POINT_oct2point(group, peer, peer_point.as_ptr(), peer_point.len(), ptr::null_mut()) != 1
                || EC_POINT_is_on_curve(group, peer, ptr::null_mut()) != 1
            {
                return Err(ssl_error("invalid P-256 peer point"));
            }
            let mut secret = [0u8; 32];
            if ECDH_compute_key(secret.as_mut_ptr(), secret.len(), peer, key, None) != 32 {
                return Err(ssl_error("ECDH_compute_key"));
            }
            Ok(secret)
        })();
        EC_POINT_free(peer);
        EC_KEY_free(key);
        result
    }
}

pub(super) type NativeAes128Ecb = NativeAesEcb<16>;
pub(super) type NativeAes256Ecb = NativeAesEcb<32>;

pub(super) struct NativeAesEcb<const KEY_LEN: usize>(*mut c_void);

// SAFETY: the EVP context is exclusively owned and has no thread affinity.
unsafe impl<const KEY_LEN: usize> Send for NativeAesEcb<KEY_LEN> {}

impl<const KEY_LEN: usize> NativeAesEcb<KEY_LEN> {
    pub(super) fn new(key: &[u8; KEY_LEN]) -> io::Result<Self> {
        init_openssl()?;
        // SAFETY: the returned context is checked before use and then owned by the wrapper.
        let ctx = unsafe { EVP_CIPHER_CTX_new() };
        if ctx.is_null() {
            return Err(ssl_error("EVP_CIPHER_CTX_new"));
        }
        let aes = Self(ctx);
        // SAFETY: ctx is fresh and the selected cipher matches the key length. ECB needs no IV.
        unsafe {
            let cipher = match KEY_LEN {
                16 => EVP_aes_128_ecb(),
                32 => EVP_aes_256_ecb(),
                _ => return Err(io::ErrorKind::InvalidInput.into()),
            };
            if EVP_EncryptInit_ex(ctx, cipher, ptr::null_mut(), key.as_ptr(), ptr::null()) != 1 {
                return Err(ssl_error("EVP_EncryptInit_ex"));
            }
            if EVP_CIPHER_CTX_set_padding(ctx, 0) != 1 {
                return Err(ssl_error("EVP_CIPHER_CTX_set_padding"));
            }
        }
        Ok(aes)
    }

    pub(super) fn encrypt_blocks(&mut self, blocks: &mut [u8]) -> io::Result<()> {
        let data = blocks.as_mut_ptr();
        let len = blocks.len() as c_int;
        let mut written = 0;
        // SAFETY: the caller bounds len to c_int and only supplies whole blocks, so EVP
        // has no buffered input and supports in-place encryption into exactly len bytes.
        let ok = unsafe { EVP_EncryptUpdate(self.0, data, &mut written, data, len) };
        if ok != 1 {
            return Err(ssl_error("EVP_EncryptUpdate"));
        }
        if written != len {
            return Err(io::Error::other("EVP_EncryptUpdate returned a partial block batch"));
        }
        Ok(())
    }
}

impl<const KEY_LEN: usize> Drop for NativeAesEcb<KEY_LEN> {
    fn drop(&mut self) {
        // SAFETY: this value owns the context from EVP_CIPHER_CTX_new and frees it once.
        unsafe { EVP_CIPHER_CTX_free(self.0) };
    }
}

pub fn sign_p256_sha256(key: &[u8; 97], msg: &[u8]) -> io::Result<Vec<u8>> {
    init_openssl()?;
    let der = sec1(key);
    let digest = crate::digest::sha256_hash(msg);
    unsafe {
        let mut p = der.as_ptr();
        let eckey = d2i_ECPrivateKey(ptr::null_mut(), &mut p, der.len() as c_long);
        if eckey.is_null() {
            return Err(ssl_error("d2i_ECPrivateKey"));
        }
        let mut sig = vec![0u8; ECDSA_size(eckey).max(0) as usize];
        let mut len: c_uint = 0;
        let ok = ECDSA_sign(0, digest.as_ptr(), 32, sig.as_mut_ptr(), &mut len, eckey);
        EC_KEY_free(eckey);
        if ok != 1 {
            return Err(ssl_error("ECDSA_sign"));
        }
        sig.truncate(len as usize);
        Ok(sig)
    }
}

pub fn verify_p256_sha256(point: &[u8], msg: &[u8], sig: &[u8]) -> bool {
    if init_openssl().is_err() {
        return false;
    }
    let digest = crate::digest::sha256_hash(msg);
    unsafe {
        let key = EC_KEY_new_by_curve_name(NID_X9_62_PRIME256V1);
        if key.is_null() {
            return false;
        }
        let ok = EC_KEY_oct2key(key, point.as_ptr(), point.len(), ptr::null_mut()) == 1
            && ECDSA_verify(0, digest.as_ptr(), 32, sig.as_ptr(), sig.len() as c_int, key) == 1;
        EC_KEY_free(key);
        crate::backend::linux::socket_stream::ERR_clear_error();
        ok
    }
}

pub struct ServerConfig {
    ctx: *mut SSL_CTX,
}

unsafe impl Send for ServerConfig {}
unsafe impl Sync for ServerConfig {}

impl ServerConfig {
    pub fn new(cert_der: &[u8], key: &ServerKey) -> io::Result<Self> {
        init_openssl()?;
        unsafe {
            let ctx = SSL_CTX_new(TLS_server_method());
            if ctx.is_null() {
                return Err(ssl_error("SSL_CTX_new"));
            }
            let config = Self { ctx };
            if SSL_CTX_ctrl(ctx, SSL_CTRL_SET_MIN_PROTO_VERSION, TLS1_2_VERSION, ptr::null_mut()) != 1 {
                return Err(ssl_error("set TLS 1.2 minimum"));
            }
            let suites = match key {
                ServerKey::P256(_) => ECDSA_SUITES,
                ServerKey::Rsa(_) => c"ECDHE-RSA-AES256-GCM-SHA384:ECDHE-RSA-CHACHA20-POLY1305:ECDHE-RSA-AES128-GCM-SHA256",
            };
            configure_groups_and_suites(ctx, false, Some(suites))?;
            if SSL_CTX_use_certificate_ASN1(ctx, cert_der.len() as c_int, cert_der.as_ptr()) != 1 {
                return Err(ssl_error("SSL_CTX_use_certificate_ASN1"));
            }
            let sec1_der;
            let (kind, der) = match key {
                ServerKey::P256(bytes) => {
                    sec1_der = crate::tls::SecretBytes(sec1(bytes));
                    (EVP_PKEY_EC, sec1_der.0.as_slice())
                }
                ServerKey::Rsa(pkcs1) => (EVP_PKEY_RSA, pkcs1.as_slice()),
            };
            if SSL_CTX_use_PrivateKey_ASN1(kind, ctx, der.as_ptr(), der.len() as c_long) != 1 {
                return Err(ssl_error("SSL_CTX_use_PrivateKey_ASN1"));
            }
            if SSL_CTX_check_private_key(ctx) != 1 {
                return Err(ssl_error("certificate does not match the key"));
            }
            Ok(config)
        }
    }

    pub(crate) fn engine(&self, strict: bool) -> io::Result<NativeEngine> {
        NativeEngine::from_context(self.ctx, true, strict)
    }

    pub fn accept(&self, tcp: TcpStream, deadline: Option<Instant>) -> io::Result<ServerStream> {
        let engine = crate::tls::TlsEngine::start(self.engine(false)?, None, false, None)?;
        ServerStream::handshake(tcp, engine, deadline)
    }
}

impl Drop for ServerConfig {
    fn drop(&mut self) {
        unsafe { SSL_CTX_free(self.ctx) };
    }
}

pub(crate) type ServerStream = crate::tls::engine::SocketPump;

#[cfg(test)]
mod tests {
    use std::ffi::c_int;
    use std::path::PathBuf;
    use std::sync::OnceLock;

    fn rsa2048() -> crate::tls::SecretBytes {
        use super::{c_void, ptr, ssl_error};
        use crate::tls::SecretBytes;
        use std::ffi::c_ulong;
        extern "C" {
            fn RSA_new() -> *mut c_void;
            fn RSA_free(key: *mut c_void);
            fn BN_new() -> *mut c_void;
            fn BN_free(bn: *mut c_void);
            fn BN_set_word(bn: *mut c_void, word: c_ulong) -> c_int;
            fn RSA_generate_key_ex(rsa: *mut c_void, bits: c_int, e: *mut c_void, cb: *mut c_void) -> c_int;
            fn i2d_RSAPrivateKey(rsa: *const c_void, out: *mut *mut u8) -> c_int;
        }
        super::init_openssl().unwrap();
        unsafe {
            let rsa = RSA_new();
            let e = BN_new();
            let result = (|| {
                if rsa.is_null() || e.is_null() || BN_set_word(e, 65537) != 1 ||
                    RSA_generate_key_ex(rsa, 2048, e, ptr::null_mut()) != 1 {
                    return Err(ssl_error("generate RSA test key"));
                }
                let len = i2d_RSAPrivateKey(rsa, ptr::null_mut());
                if len <= 0 { return Err(ssl_error("measure RSA test key")); }
                let mut der = SecretBytes(vec![0; len as usize]);
                let mut out = der.0.as_mut_ptr();
                if i2d_RSAPrivateKey(rsa, &mut out) != len { return Err(ssl_error("export RSA test key")); }
                Ok(der)
            })();
            BN_free(e);
            RSA_free(rsa);
            result.unwrap()
        }
    }

    #[test]
    fn rsa_leaf_from_a_ca_serves_tls13_and_tls12() {
        use crate::tls::{self, engine::SocketPump, pem, x509, CertifiedKey, TlsServer};
        use crate::backend::linux::socket_stream::tls12_client;
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::time::{Duration, Instant};

        let pkcs1 = rsa2048();
        let mut fields = tls::der_only(&pkcs1.0, 0x30).unwrap();
        tls::der_field(&mut fields, 2).unwrap();
        let n = tls::rsa_integer(&mut fields).unwrap();
        let e = tls::rsa_integer(&mut fields).unwrap();
        let ca = super::generate_p256().unwrap();
        let root_tbs = x509::ca_tbs("test issuer", &ca[..65]);
        let root = x509::certificate(&root_tbs, &tls::sign_p256_sha256(&ca, &root_tbs).unwrap());
        let tbs = x509::issued_tbs("test issuer", "makepad.example", &x509::rsa_spki(n, e));
        let signature = tls::sign_p256_sha256(&ca, &tbs).unwrap();
        assert!(tls::verify_p256_sha256(&ca[..65], &tbs, &signature), "issuer signed the RSA leaf");
        let leaf = x509::certificate(&tbs, &signature);
        let cert = pem::encode("CERTIFICATE", &leaf);
        let rsa = pem::encode("RSA PRIVATE KEY", &pkcs1.0);
        let ca_cert = pem::encode("CERTIFICATE", &root);
        let wrong_type = CertifiedKey::from_pem(ca_cert.as_bytes(), rsa.as_bytes()).err().expect("refuse type mismatch");
        assert_eq!(wrong_type.to_string(), "the key is RSA, the certificate names P-256", "name both key types");
        let mut other_n = n.to_vec();
        *other_n.last_mut().unwrap() ^= 2;
        let other = pem::encode("RSA PRIVATE KEY", &x509::placeholder_pkcs1(&other_n, e));
        let mismatch = CertifiedKey::from_pem(cert.as_bytes(), other.as_bytes()).err().expect("refuse different modulus");
        assert_eq!(mismatch.to_string(), "the key does not belong to this certificate", "pair check precedes OS import");

        let pkcs8 = pem::encode("PRIVATE KEY", &x509::pkcs8(true, &pkcs1.0));
        let first = CertifiedKey::from_pem(cert.as_bytes(), pkcs8.as_bytes()).unwrap();
        let pin = first.fingerprint();
        let second = CertifiedKey::from_pem(cert.as_bytes(), rsa.as_bytes()).unwrap();
        assert_eq!(second.fingerprint(), pin, "both key wrappers load the same leaf");
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let timeout = Duration::from_secs(10);
        let server = std::thread::spawn(move || {
            for (key, expect_tls12) in [(first, false), (second, true)] {
                let server = TlsServer::from_certified_key(key).unwrap();
                let (tcp, _) = listener.accept().unwrap();
                let mut stream = server.accept_until(tcp, Instant::now() + timeout).unwrap();
                assert_eq!(stream.inner.engine.native.is_tls12().unwrap(), expect_tls12, "negotiated TLS 1.3 by default and 1.2 when held");
                stream.set_read_timeout(Some(timeout)).unwrap();
                let mut buf = [0; 5];
                stream.read_exact(&mut buf).unwrap();
                stream.write_all(&buf).unwrap();
                stream.flush().unwrap();
            }
        });
        fn echo(mut stream: impl Read + Write) {
            stream.write_all(b"hello").unwrap();
            stream.flush().unwrap();
            let mut buf = [0; 5];
            stream.read_exact(&mut buf).unwrap();
            assert_eq!(&buf, b"hello", "five bytes echoed over TLS");
        }
        let (client, captured) = crate::SocketStream::connect_capture("127.0.0.1", &address.port().to_string()).unwrap();
        assert_eq!(tls::fingerprint(&captured), pin, "default client saw the issued leaf");
        client.set_read_timeout(Some(timeout)).unwrap();
        echo(client);
        let tcp = TcpStream::connect_timeout(&address, timeout).unwrap();
        tcp.set_read_timeout(Some(timeout)).unwrap();
        let held = SocketPump::handshake(tcp, tls12_client(None), Some(Instant::now() + timeout)).unwrap();
        assert_eq!(tls::fingerprint(held.engine.server_certificate_der().unwrap()), pin, "TLS 1.2 client saw the issued leaf");
        echo(held);
        server.join().unwrap();
    }

    const ROLE: &str = "MAKEPAD_NETWORK_EXIT_CHECK";
    static AT_EXIT: OnceLock<(PathBuf, [u8; 65], Vec<u8>)> = OnceLock::new();

    extern "C" fn check_at_exit() {
        let (out, point, sig) = AT_EXIT.get().unwrap();
        let _ = std::fs::write(out, if super::verify_p256_sha256(point, b"exit", sig) { "checks" } else { "fails" });
    }

    /// A signature checked while the process exits, the way a node's other threads check orders
    /// while it exits for its self-update: by an exit handler registered before OpenSSL's first
    /// use, so it runs after any handler OpenSSL registers (in a child: it only runs at exit).
    #[test]
    fn a_signature_still_checks_while_the_process_exits() {
        if let Some(out) = std::env::var_os(ROLE) {
            extern "C" {
                fn atexit(f: extern "C" fn()) -> c_int;
            }
            unsafe { atexit(check_at_exit) };
            let key = super::generate_p256().unwrap();
            let sig = super::sign_p256_sha256(&key, b"exit").unwrap();
            AT_EXIT.set((out.into(), key[..65].try_into().unwrap(), sig)).unwrap();
            std::process::exit(0);
        }
        let out = std::env::temp_dir().join(format!("makepad-network-exit-check-{}", std::process::id()));
        let _ = std::fs::remove_file(&out);
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tls::platform::tests::a_signature_still_checks_while_the_process_exits", "--nocapture"])
            .env(ROLE, &out)
            .status()
            .unwrap();
        let seen = std::fs::read_to_string(&out).unwrap_or_default();
        let _ = std::fs::remove_file(&out);
        assert!(status.success(), "{status}");
        assert_eq!(seen, "checks", "a valid signature failed its check during exit: OpenSSL's exit handler ran first");
    }
}
