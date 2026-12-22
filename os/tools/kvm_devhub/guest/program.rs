// SPDX-License-Identifier: MIT OR Apache-2.0
//! A small program the embedded JIT can patch while the controller owns the next call.
#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::net::TcpStream;

#[inline(never)]
fn answer() -> u8 { 41 }

fn main() {
    let home = std::path::PathBuf::from(std::env::var("MAKEPAD_TEST_HOME").unwrap());
    assert!(std::fs::read_dir(&home).unwrap().next().is_none());
    let data = std::path::PathBuf::from(std::env::var("DATA").unwrap());
    assert_eq!(std::fs::read(data.join("bin/tool")).unwrap(), b"seed");
    std::fs::write(home.join("marker"), b"private").unwrap();
    assert_eq!(std::fs::read(home.join("marker")).unwrap(), b"private");
    let addr = std::env::args().nth(1).expect("controller address");
    let mut pipe = TcpStream::connect(addr).unwrap();
    loop {
        pipe.write_all(&[answer()]).unwrap();
        let mut next = [0];
        pipe.read_exact(&mut next).unwrap();
        if next == [0] { break; }
    }
}
