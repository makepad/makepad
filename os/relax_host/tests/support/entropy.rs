// Host tests have no kernel PAL. Use the test host's entropy source
// without linking the resident shim's allocator and libc into the test.
#[no_mangle]
unsafe extern "C" fn mkp_getrandom_crypto(out: *mut u8, len: usize) -> u32 {
    extern "C" { fn getentropy(buf: *mut u8, len: usize) -> i32; }
    for start in (0..len).step_by(256) {
        // SAFETY: the PAL caller provides len writable bytes. getentropy
        // accepts at most 256 bytes and returns zero only for a full draw.
        if unsafe { getentropy(out.add(start), (len - start).min(256)) } != 0 { return 0; }
    }
    1
}
