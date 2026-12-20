//! The fleet node's runners, VM leases and guest crash reports against scripted guests over
//! loopback, without the resident JIT or a hypervisor.
#![cfg(feature = "relax")]
#[path = "../src/devhub_node.rs"]
pub mod devhub_node;
