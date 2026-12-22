//! The fleet node's runners, VM leases and guest crash reports against scripted guests over
//! loopback, without the resident JIT or a hypervisor.
#![cfg(feature = "relax")]
#[path = "../src/devhub_node.rs"]
pub mod devhub_node;
#[cfg(feature = "vm-host")]
#[path = "../src/pal_hypervisor.rs"]
pub mod pal_hypervisor;
#[cfg(all(feature = "gpu-pci", target_arch = "x86_64"))]
#[path = "../src/makepados_vm.rs"]
pub mod makepados_vm;

#[cfg(makepad_os)]
#[path = "support/entropy.rs"]
mod entropy;

// Linking the stack symbolizer pulls in the compiler's code publisher and
// persistent store. This host has neither a JIT reservation nor a mapped
// store handle. A write, retirement or release here is a test failure.
#[cfg(makepad_os)]
mod pal {
    #[no_mangle]
    extern "C" fn __mkp_wx_reserve_unit(_: u64, _: usize, _: usize) -> u64 { 0 }
    #[no_mangle]
    extern "C" fn __mkp_code_alias(_: u64) -> u64 { 0 }
    #[no_mangle]
    extern "C" fn __mkp_code_publish_caps() -> u32 { 0 }
    #[no_mangle]
    extern "C" fn __mkp_code_publish_sync(_: u64, _: usize) -> i32 { unreachable!("no JIT mappings") }
    #[cfg(target_arch = "aarch64")]
    #[no_mangle]
    extern "C" fn __mkp_icache_sync(_: u64, _: usize) { unreachable!("no JIT mappings") }
    #[no_mangle]
    extern "C" fn __mkp_wx_retire_unit(_: u64, _: usize, _: usize) { unreachable!("no JIT mappings") }
    #[no_mangle]
    extern "C" fn __mkp_store_release(_: u64) -> i32 { unreachable!("no mapped store handles") }
}
