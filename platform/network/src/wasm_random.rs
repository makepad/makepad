//! Browser entropy supplied by the WebCrypto host import.
#[link(wasm_import_module = "env")]
extern "C" {
    fn js_crypto_random(ptr: u32, len: u32);
}

pub fn os_random(buf: &mut [u8]) -> std::io::Result<()> {
    // WebCrypto limits one getRandomValues call to 65,536 bytes.
    for chunk in buf.chunks_mut(65_536) {
        // The import synchronously fills this writable slice or throws.
        unsafe { js_crypto_random(chunk.as_mut_ptr() as u32, chunk.len() as u32) };
    }
    Ok(())
}
