//! The host side of the agent micro-VM. See `Cargo.toml` for the map.

extern crate alloc;

pub mod backend;
pub mod cow_workspace;
pub mod hv_virtio;
pub mod makepados_vm;
pub mod proxy;
pub mod softvm_backend;
pub mod supervisor;
pub mod terminal;
#[cfg(target_os = "macos")]
pub mod vz_macos;

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests;

pub use makepad_agent_vm_init as init;
pub use makepad_agent_vm_proto as proto;
pub use makepad_os_vmm as vmm;
