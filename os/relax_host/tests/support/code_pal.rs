//! Linking the compiler's symbolizer and heaps pulls in its code publisher and
//! persistent store. This host has neither a JIT reservation nor a mapped
//! store handle. A write, retirement or release here is a test failure.
#[no_mangle]
extern "C" fn __mkp_wx_reserve_unit(_: u64, _: usize, _: usize) -> u64 { 0 }
#[no_mangle]
extern "C" fn __mkp_code_alias(_: u64) -> u64 { 0 }
#[no_mangle]
extern "C" fn __mkp_code_publish_caps() -> u32 { 0 }
#[no_mangle]
extern "C" fn __mkp_code_publish_sync(_: u64, _: usize) -> i32 { unreachable!("no JIT mappings") }
#[cfg(target_arch = "aarch64")]
#[no_mangle]
extern "C" fn __mkp_icache_sync(_: u64, _: usize) { unreachable!("no JIT mappings") }
#[no_mangle]
extern "C" fn __mkp_wx_retire_unit(_: u64, _: usize, _: usize) { unreachable!("no JIT mappings") }
#[no_mangle]
extern "C" fn __mkp_wx_protect_rx(_: u64, _: usize, _: u8) -> i32 { unreachable!("no JIT mappings") }
#[no_mangle]
extern "C" fn __mkp_store_release(_: u64) -> i32 { unreachable!("no mapped store handles") }
