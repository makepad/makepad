// SPDX-License-Identifier: MIT OR Apache-2.0
//! Exercise the same control client with the resident TLS and entropy ABI.
#[cfg(makepad_os)]
#[path = "support/entropy.rs"]
mod entropy;
#[path = "../../../libs/devhub/client/tests/control.rs"]
mod control;
