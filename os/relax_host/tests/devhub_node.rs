//! The fleet node's runners, VM leases and guest crash reports against scripted guests over
//! loopback, without the resident JIT or a hypervisor.
#![cfg(feature = "relax")]
#[path = "../src/devhub_node.rs"]
pub mod devhub_node;
#[path = "../src/retired_apps.rs"]
pub mod retired_apps;
#[cfg(feature = "vm-host")]
#[path = "../src/pal_hypervisor.rs"]
pub mod pal_hypervisor;
#[cfg(all(feature = "gpu-pci", target_arch = "x86_64"))]
#[path = "../src/makepados_vm.rs"]
pub mod makepados_vm;

#[cfg(makepad_os)]
#[path = "support/entropy.rs"]
mod entropy;

#[cfg(makepad_os)]
#[path = "support/code_pal.rs"]
mod code_pal;
