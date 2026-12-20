//! The host side of the agent micro-VM. See `Cargo.toml` for the map.
//! [`exec_client`] runs programs on pipes in the guest; [`path_map`]
//! translates paths between the host workspace and the guest's.

extern crate alloc;

pub mod backend;
pub mod cow_workspace;
pub mod exec_client;
pub mod hv_virtio;
pub mod makepados_vm;
pub mod path_map;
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
/// What a broker behind [`makepados_vm::BridgeHosts::aios`] implements and sees.
pub use makepad_os_vmm::vsock_bridge::{AiosCall, AiosReply, AiosTarget};
