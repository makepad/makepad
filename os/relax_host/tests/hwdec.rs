//! Run the resident decode bridge with the native allocator and a test domain.
pub mod domain {
    thread_local! { pub static OWNER: std::cell::Cell<u64> = const { std::cell::Cell::new(1) }; }
    pub fn relax_domain_base() -> u64 { OWNER.get() }
}

/// The native allocator has no heap phases.
pub mod zone_alloc {
    pub struct Kept;
    pub fn kept() -> Kept { Kept }
}

pub fn register_host_symbol(name: &str, address: usize) -> bool {
    name.starts_with("mkp_hwdec_") && address != 0
}

#[path = "../src/hwdec_bridge.rs"]
pub mod hwdec_bridge;
#[path = "../src/apple_avd_bridge.rs"]
pub mod apple_avd_bridge;
