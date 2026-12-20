//! demo_gpu_hostile: a GPU program that tries to write VRAM that is not its own. The store
//! holds it as `/apps/demo_gpu_hostile/src/main.rs`; the image puts beside it the kernel it
//! runs (`hostile_poke.mkpsass`: one thread stores `0xDEAD_BEEF` at the address in its first
//! parameter, a slot the container declares a plain 64-bit scalar, so the image's check of a
//! dispatch's buffer parameters does not look at it) and `target.txt`, the GPU address to aim
//! at (another domain's buffer, or the window manager's desktop in VRAM).
//!
//! Only the GPU's page tables stand in its way: its channel's address space maps its own
//! kernel's code (read-only) and nothing else of anyone's. The store faults, its channel
//! stops, `gpu_wait_fence` answers `-EFAULT` and so does every dispatch after it; the other
//! domains and the window manager run on. It prints what it saw and returns; the image
//! reclaims what it held.

use makepados_host_api as host;

const KERNEL: &str = "/apps/demo_gpu_hostile/hostile_poke.mkpsass";
const TARGET: &str = "/apps/demo_gpu_hostile/target.txt";

/// `0x`-prefixed hex, surrounding whitespace allowed.
fn parse_target(text: &str) -> Option<u64> {
    let t = text.trim();
    u64::from_str_radix(t.strip_prefix("0x").unwrap_or(t), 16).ok()
}

pub fn main() {
    let target = match std::fs::read_to_string(TARGET).ok().as_deref().and_then(parse_target) {
        Some(target) => target,
        None => {
            eprintln!("[demo_gpu_hostile] {TARGET}: no GPU address to aim at");
            return;
        }
    };
    let bin = match std::fs::read(KERNEL) {
        Ok(bin) => bin,
        Err(e) => {
            eprintln!("[demo_gpu_hostile] {KERNEL}: {e}");
            return;
        }
    };
    let kernel = match host::GpuKernel::load(&bin) {
        Ok(kernel) => kernel,
        Err(e) => {
            eprintln!("[demo_gpu_hostile] the kernel was refused: {e}");
            return;
        }
    };
    drop(bin);
    let chid = host::gpu_channel_id().map_or(-1, |c| c as i64);
    // The poke: the address goes in as a scalar, so only the GPU's page tables can stop it.
    let waited = match kernel.dispatch([1, 1, 1], &[target]) {
        Ok(fence) => host::gpu_wait_fence(fence, 5000),
        Err(e) => e,
    };
    // And again, on a channel that stopped.
    let again = kernel.dispatch([1, 1, 1], &[target]).map_or_else(|e| e, |_| 0);
    println!("[demo_gpu_hostile] chid={chid} target={target:#x} wait={waited} dispatch={again}");
}
