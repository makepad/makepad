//! Shared PAL randomness. Only bounded, stack-only work runs under the leaf lock.

use crate::arch::CurrentArch;
use makepad_os_core::{
    aead::wipe_bytes,
    csprng::FastKeyErasureRng,
    sync::{rank, RankedIrqSpinLock, LOCK_FLAG_NO_ALLOC, LOCK_FLAG_RT_SAFE},
};

pub(crate) static RNG: RankedIrqSpinLock<FastKeyErasureRng, CurrentArch, { rank::WAITFREE }, { LOCK_FLAG_NO_ALLOC | LOCK_FLAG_RT_SAFE }> =
    RankedIrqSpinLock::new(FastKeyErasureRng::new());

/// Stage a bounded draw with IRQs masked, then copy to the faultable destination
/// after releasing the lock. Even an empty request advances the key once.
pub(crate) fn fill(len: usize, reseed: fn(&mut FastKeyErasureRng), mut copy: impl FnMut(usize, &[u8]) -> Result<(), i32>) -> usize {
    let mut buf = [0; 256];
    let mut off = 0;
    loop {
        let n = (len - off).min(buf.len());
        {
            let mut rng = RNG.lock();
            if rng.needs_reseed() { reseed(&mut rng); }
            rng.fill_bytes(&mut buf[..n]);
        }
        let copied = copy(off, &buf[..n]);
        wipe_bytes(&mut buf[..n]);
        if copied.is_err() { return off; }
        off += n;
        if off == len { return len; }
    }
}
