//! Source patches from the network, applied to the running programs.
//!
//! The kernel's safe-mode responder takes a source patch off the wire (a path and the file's
//! new text) and queues it; a patch service sleeps on that queue (`next_patch`). The bring-up
//! harnesses write a patch to the store, so the next boot compiles the new text, and then
//! apply it to the running unit as one live-reload transaction: the functions the edit
//! changed are compiled and installed while every domain keeps running. Their answer carries
//! how long that took. The boot app's edit service (`app_boot::edits`) answers with text.

use makepad_os_core::abi::KernelPalTable;
use makepad_os_core::ota::OtaPatchMeta;
#[cfg(feature = "selftest")]
use makepad_os_core::ota::OtaStatus;
#[cfg(feature = "selftest")]
use makepad_os_std_shim as shim;
#[cfg(feature = "selftest")]
use relax_compiler::jit::Unit;
#[cfg(feature = "selftest")]
use relax_compiler::owner;
#[cfg(feature = "selftest")]
use relax_compiler::reload::{self, Edit, Rung};
#[cfg(feature = "selftest")]
use std::time::Instant;

/// One applied patch.
#[cfg(feature = "selftest")]
pub struct PatchStats {
    pub seq: u32,
    /// From the patch in hand to the answer about to be sent: the store write, the reload.
    pub patch_us: u32,
    pub path: String,
    /// The program's file the patch edited: its place in the program's file list.
    pub file: u32,
}

/// Sleeps until the responder has queued a source patch (`init_seq`: the queue's sequence
/// number when the caller made itself the consumer) or `timeout_ns` passes, writes the patch
/// to the store, applies it to the unit `up` and answers its sender.
///
/// Cost of a patch: one store write (copy-on-write: the value's blocks and the superblock),
/// one reload transaction (the edited file is parsed, its changed bodies are compiled and
/// installed), one answer frame. No polling: the wait is a sleep the responder ends.
#[cfg(feature = "selftest")]
pub fn wait_and_apply_one_patch(pal: &KernelPalTable, up: *mut Unit, init_seq: u32, timeout_ns: i64) -> Result<PatchStats, String> {
    wait_and_handle_patch(pal, init_seq, timeout_ns, |path, source| {
        // Reject unrelated keys before mutating the store. Drivers require a separate
        // remove, sandbox validation and probe, never the application's body patch path.
        if path.starts_with("/drivers/") {
            return Err((OtaStatus::BadPayload, "driver patches require a driver host".into()));
        }
        let file = owner::call(owner::Class::Program, || unsafe { (*up).prog.file_paths.iter().rposition(|p| p == path).map(|i| i as u32) });
        let Some(file) = file else { return Err((OtaStatus::BadPayload, format!("{path} is not a file of the running program"))) };
        store_source(pal, path, source).map_err(|why| (OtaStatus::InternalError, why))?;
        let edit = Edit { file, path: path.to_string(), src: source.to_vec() };
        let outcome = unsafe { reload::apply_with_sources(up, vec![edit], &[]) };
        if outcome.rung != Rung::Patch {
            return Err((OtaStatus::BadPayload, format!("the patch of {path} was not installed ({}): {}", outcome.rung.name(), outcome.lines.join("; "))));
        }
        Ok(file)
    })
}

#[cfg(feature = "selftest")]
pub fn store_source(pal: &KernelPalTable, path: &str, source: &[u8]) -> Result<(), String> {
    let put = (pal.store_put)(path.as_ptr(), path.len(), source.as_ptr(), source.len());
    if put < 0 {
        return Err(format!("{path} cannot be written to the store: error {}", -put));
    }
    shim::invalidate_ram_path(path);
    Ok(())
}

/// One consumer per running image. Only the consumer decides which paths are writable.
/// A successful acknowledgement follows both installation and persistence.
#[cfg(feature = "selftest")]
pub fn wait_and_handle_patch(
    pal: &KernelPalTable,
    init_seq: u32,
    timeout_ns: i64,
    apply: impl FnOnce(&str, &[u8]) -> Result<u32, (OtaStatus, String)>,
) -> Result<PatchStats, String> {
    // A negative timeout is no deadline at all: the wait ends with a patch.
    let deadline: Option<u64> = (timeout_ns >= 0).then(|| (pal.monotonic_ns)().saturating_add(timeout_ns as u64));
    let stopping = || crate::ipc::STOP_DOMAINS.load(std::sync::atomic::Ordering::Acquire);
    let Some((meta, payload)) = next_patch(pal, &mut { init_seq }, deadline, stopping)? else {
        return Err(format!("no source patch arrived in {} ms", timeout_ns / 1_000_000));
    };
    let started = Instant::now();
    let refuse = |status: OtaStatus, why: String| -> Result<PatchStats, String> {
        (pal.ota_patch_ack)(&meta, status as u16, 0);
        Err(why)
    };
    let (path, source) = match split_polled(&payload) {
        Ok(split) => split,
        Err(why) => return refuse(OtaStatus::BadPayload, why.to_string()),
    };
    let file = match apply(path, source) {
        Ok(file) => file,
        Err((status, why)) => return refuse(status, why),
    };
    let patch_us = started.elapsed().as_micros().min(u128::from(u32::MAX)) as u32;
    (pal.ota_patch_ack)(&meta, OtaStatus::Ok as u16, patch_us);
    Ok(PatchStats { seq: meta.seq, patch_us, path: path.to_string(), file })
}

/// The next queued patch: its meta and payload (`split_polled`). Sleeps until the responder
/// queues one (`last_seq`: the queue's sequence number the caller saw last) or `deadline`
/// passes (`Ok(None)`). Without a deadline it wakes every 250 ms to ask `stop`. The first call
/// makes this image the consumer: until then the responder refuses patches.
pub fn next_patch(pal: &KernelPalTable, last_seq: &mut u32, deadline: Option<u64>, stop: impl Fn() -> bool)
    -> Result<Option<(OtaPatchMeta, Vec<u8>)>, String> {
    let mut meta = OtaPatchMeta { seq: 0, peer_ip: [0; 4], peer_mac: [0; 6], peer_port: 0 };
    let mut buf = vec![0u8; 64 << 10];
    loop {
        if stop() { return Err("the patch service is stopping".into()); }
        let n = (pal.ota_patch_poll)(&mut meta, buf.as_mut_ptr(), buf.len());
        if n < 0 {
            return Err(format!("the patch queue cannot be read: error {}", -n));
        }
        let n = n as usize;
        if n > buf.len() {
            buf.resize(n, 0); // a patch larger than the buffer stays queued: once more
            continue;
        }
        if n != 0 {
            buf.truncate(n);
            return Ok(Some((meta, buf)));
        }
        let wait_ns = match deadline {
            None => 250_000_000, // wake on a patch immediately, or to observe shutdown
            Some(deadline) => {
                let now = (pal.monotonic_ns)();
                if now >= deadline { return Ok(None); }
                (deadline - now).min(i64::MAX as u64) as i64
            }
        };
        *last_seq = (pal.ota_patch_wait)(*last_seq, wait_ns);
    }
}

/// A polled patch's path and source: the PAL puts a NUL between them.
pub fn split_polled(payload: &[u8]) -> Result<(&str, &[u8]), &'static str> {
    let nul = payload.iter().position(|&b| b == 0).ok_or("a patch without a path")?;
    let path = std::str::from_utf8(&payload[..nul]).map_err(|_| "a patch whose path is not UTF-8")?;
    Ok((path, &payload[nul + 1..]))
}
