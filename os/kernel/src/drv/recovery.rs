//! Recovery of a failed attachment: the reset escalation ladder over
//! `makepad_os_core::drv::lifecycle`, and the fault capture it leaves behind.
//!
//! A device that broke its contract (a request timed out, a ring came back malformed) is failed
//! under the generation that saw it, its DMA leases are quarantined and its interrupt lines
//! masked and retired before anything touches the hardware. Then each reset scope of its
//! ladder is tried in turn, under a fresh generation each time, so no token, lease or route of
//! an earlier attempt stays valid. A scope counts only once the device acknowledged it and both
//! ledgers prove the old generations gone: the DMA ledger frees quarantined leases only for a
//! scope that stops the device's DMA. The lifecycle's reset budget bounds the whole ladder.
//!
//! What the device left behind is captured first ([`FaultCapture`]: its leases, its interrupt
//! line's storm state, the executive timers' lateness and its newest flight records), printed
//! once and kept in the flight ring with every step after it. A device no scope recovers stays
//! failed with its DMA quarantined: contained, never handed back to the allocator.

use super::{dma, irq, now_ns, recent, record};
use crate::executive::timer;
use core::fmt;
use makepad_os_core::drv::irq::IrqDiagnostics;
use makepad_os_core::drv::lifecycle::{DriverLifecycle, DriverState, FailReason, InitToken, LifecycleError, ResetScope};
use makepad_os_core::drv::resources::{DeviceId, Generation};
use makepad_os_core::flight_ring::FlightEvent;
use makepad_os_core::timer::TimerStats;

/// Flight records a capture keeps.
const RECENT: usize = 8;

/// A failed device's state, taken after its DMA was quarantined and before any reset.
pub struct FaultCapture {
    device: DeviceId,
    generation: Generation,
    reason: FailReason,
    at_ns: u64,
    quarantined: usize,
    quarantined_bytes: u64,
    irq: Option<IrqDiagnostics>,
    timers: TimerStats,
    recent: [FlightEvent; RECENT],
    recent_len: usize,
}

impl FaultCapture {
    fn take(device: DeviceId, generation: Generation, reason: FailReason, quarantined: usize) -> Self {
        let mut recent_events = [FlightEvent::default(); RECENT];
        let recent_len = recent(device, &mut recent_events);
        Self {
            device, generation, reason, at_ns: now_ns(), quarantined,
            quarantined_bytes: dma::quarantined_bytes(device),
            irq: irq::DEVICES.diagnostics_of(device),
            timers: timer::stats(),
            recent: recent_events, recent_len,
        }
    }
}

impl fmt::Display for FaultCapture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[drv] fault: device {:#x} generation {} {:?} at {} ms: {} DMA leases quarantined ({} bytes held)",
            self.device.0, self.generation.0, self.reason, self.at_ns / 1_000_000, self.quarantined, self.quarantined_bytes)?;
        if let Some(d) = &self.irq {
            write!(f, "; irq {} {:?}{} arrivals {} useful {} empty {} late {} in flight {}",
                d.route.0, d.state, if d.retired { " retired" } else { "" }, d.arrivals, d.useful, d.empty, d.late, d.outstanding)?;
        }
        let t = &self.timers;
        write!(f, "; timers expired {} late {} (max {} us) clock regressions {}",
            t.expired, t.late_over_threshold, t.max_lateness_ns / 1_000, t.clock_regressions)?;
        for e in &self.recent[..self.recent_len] {
            write!(f, "\n[drv]   at {} ms tag {:#010x} {:#018x} {:#018x}", e.tsc_ns / 1_000_000, e.tag, e.arg0, e.arg1)?;
        }
        Ok(())
    }
}

/// Fails `lifecycle`'s generation `failed` for `reason` and climbs `ladder`: `reset(scope)`
/// performs one scope and says whether the device acknowledged it. Returns the new generation's
/// init token: the driver grants its memory, attaches its routes and activates under it. `None`
/// leaves the device failed and contained.
pub fn reset_device(lifecycle: &DriverLifecycle, failed: Generation, reason: FailReason, ladder: &[ResetScope],
    mut reset: impl FnMut(ResetScope) -> bool) -> Option<InitToken> {
    let device = lifecycle.device();
    match lifecycle.fail(failed, reason) {
        // Another reporter of the same generation failed it first.
        Ok(()) | Err(LifecycleError::InvalidTransition { from: DriverState::Failed, .. }) => record(lifecycle.flight()),
        Err(e) => {
            kprintln!("[drv] device {:#x}: no reset for generation {}: {:?}", device.0, failed.0, e);
            return None;
        }
    }
    let quarantined = dma::quarantine(device, failed);
    // Masks the lines now; each rung proves the retirement again for its own generations.
    let _ = irq::DEVICES.retire(device, failed);
    kprintln!("{}", FaultCapture::take(device, failed, reason, quarantined));
    let mut generation = failed;
    for &scope in ladder {
        let token = match lifecycle.begin_reset(generation, scope) {
            Ok(token) => token,
            Err(e) => {
                kprintln!("[drv] device {:#x}: reset ladder stopped before {:?}: {:?}", device.0, scope, e);
                break;
            }
        };
        generation = token.generation();
        record(lifecycle.flight());
        if reset(scope) {
            let old = Generation(generation.0 - 1);
            match (dma::clear_after_reset(&token), irq::DEVICES.retire(device, old)) {
                (Ok(dma), Ok(irq)) => match lifecycle.finish_reset(token, dma, irq) {
                    Ok(init) => {
                        record(lifecycle.flight());
                        kprintln!("[drv] device {:#x}: recovered by a {:?} reset as generation {}", device.0, scope, generation.0);
                        return Some(init);
                    }
                    Err(e) => kprintln!("[drv] device {:#x}: {:?} reset not accepted: {:?}", device.0, scope, e),
                },
                (dma, irq) => kprintln!("[drv] device {:#x}: {:?} reset left DMA {:?}, interrupts {:?}", device.0, scope, dma.err(), irq.err()),
            }
        } else {
            kprintln!("[drv] device {:#x}: {:?} reset not acknowledged", device.0, scope);
        }
        let _ = lifecycle.fail(generation, FailReason::ResetFailed);
        record(lifecycle.flight());
    }
    let _ = dma::quarantine(device, generation);
    kprintln!("[drv] device {:#x}: contained as failed, {} DMA bytes stay quarantined", device.0, dma::quarantined_bytes(device));
    None
}

/// Gives up `lifecycle`'s generation `generation` for `reason`, before or after it served.
/// `stopped`: the device acknowledged a reset and the driver reclaimed every lease. Returns
/// whether it detached clean, so its memory may be freed; otherwise its leases stay quarantined
/// and the device stays failed.
pub fn abandon(lifecycle: &DriverLifecycle, generation: Generation, reason: FailReason, stopped: bool) -> bool {
    let device = lifecycle.device();
    match lifecycle.fail(generation, reason) {
        Ok(()) | Err(LifecycleError::InvalidTransition { from: DriverState::Failed, .. }) => {}
        Err(e) => {
            kprintln!("[drv] device {:#x}: abandon refused for generation {}: {:?}", device.0, generation.0, e);
            return false;
        }
    }
    let irq = irq::DEVICES.retire(device, generation);
    let dma = dma::retire(device, generation);
    let detached = match (stopped, dma, irq) {
        (true, Ok(dma), Ok(irq)) => lifecycle.detach_failed(generation, dma, irq)
            .map_err(|e| kprintln!("[drv] device {:#x}: detach refused: {:?}", device.0, e)).is_ok(),
        _ => false,
    };
    if !detached {
        let _ = dma::quarantine(device, generation);
        kprintln!("[drv] device {:#x}: stop not proved, {} DMA bytes stay quarantined", device.0, dma::quarantined_bytes(device));
    }
    record(lifecycle.flight());
    detached
}
