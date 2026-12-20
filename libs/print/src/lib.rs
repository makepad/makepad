#![forbid(unsafe_code)]

//! Driverless printing. Use PrintWorker from the UI. The lower-level clients
//! perform synchronous I/O and belong on a worker thread.

pub mod config;
pub mod document;
mod http;
pub mod ipp;
pub mod mdns;
#[cfg(test)]
mod mock;
pub mod raster;
pub mod transport;
pub mod types;
pub mod worker;

pub use config::PrinterRegistry;
pub use document::*;
pub use ipp::IppClient;
pub use transport::{IppTransport, NetworkTransport};
pub use types::*;
pub use worker::{PrintCommand, PrintWorker};
