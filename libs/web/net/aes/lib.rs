//! Safe callbacks for the browser's record and header protection layers.
//! makepad-network owns the CPU and symbol boundaries: native instructions,
//! or the MakepadOS resident's and the JIT host's exports under Relax.
use makepad_os_net::{aead_ext::Aes256GcmBackend, crypto::Aes128Ecb};

pub fn aes256_gcm() -> Option<Aes256GcmBackend> {
    #[cfg(not(target_arch = "wasm32"))]
    return makepad_network::tls::aes256_gcm_backend();
    #[cfg(target_arch = "wasm32")]
    None
}

pub fn aes128_ecb() -> Option<Aes128Ecb> {
    #[cfg(not(target_arch = "wasm32"))]
    return makepad_network::tls::aes128_ecb_backend();
    #[cfg(target_arch = "wasm32")]
    None
}
