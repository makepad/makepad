//! The debug-exit port of the test hypervisor (`isa-debug-exit` in QEMU, the same port in
//! `makepad-kvm`): one byte written to 0xF4 ends the run with a verdict.

use crate::arch::x86_64::{halt_forever, outb};

const EXIT_PORT: u16 = 0xF4;
const PASS: u8 = 0x10;
const FAIL: u8 = 0x11;

pub fn exit(pass: bool) -> ! {
    outb(EXIT_PORT, if pass { PASS } else { FAIL });
    halt_forever()
}
