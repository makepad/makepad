//! Exercise the resident encoder bridges with the native test process's allocator and threads.
//! Only the resident symbol table and current Relax domain are supplied by the harness.

pub mod domain {
    pub fn relax_domain_base() -> u64 { 0 }
}

/// The native allocator has no heap phases.
pub mod zone_alloc {
    pub struct Kept;
    pub fn kept() -> Kept { Kept }
}

pub fn register_host_symbol(name: &str, address: usize) -> bool {
    name.starts_with("mkp_hwenc_") && address != 0
}

#[path = "../src/apple_video_bridge.rs"]
pub mod apple_video_bridge;
#[path = "../src/hwenc_bridge.rs"]
pub mod hwenc_bridge;
#[path = "../src/wm_authority.rs"]
pub mod wm_authority;
