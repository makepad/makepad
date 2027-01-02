//! The kernel half of the driver contracts in `makepad_os_core::drv`: where the pure rules
//! (grants and probe order, the lifecycle state machine, the DMA ledger, the IRQ registry,
//! mailbox obligations, power and thermal policy) meet this machine's clock, caches,
//! interrupt-controller line masks and executive timers.
//!
//! Every transition, storm decision, quarantine and recovery step writes one structured record
//! into a lock-free flight ring, so interrupt handlers and fault paths can report without a
//! console lock and a wedged device leaves its story behind.
//!
//! Attached through it: the VirtIO block and input devices of x86_64 and the VirtIO input
//! device of the arm64 virtual board (`dma`, `irq`, `recovery`, device power leases), the arm64
//! boards' package thermal sensor (`power`) and the Apple PMP firmware mailbox (`mailbox`).
//! The RK3399 board's interrupt lines go through `irq` too; none of its drivers has attached one.

#[cfg(any(target_arch = "x86_64", feature = "board-virt"))]
pub mod dma;
#[cfg(any(target_arch = "x86_64", all(feature = "board-rk3399", not(feature = "board-apple"))))]
pub mod irq;
#[cfg(feature = "board-apple")]
pub mod mailbox;
pub mod power;
#[cfg(any(target_arch = "x86_64", feature = "board-virt"))]
pub mod recovery;

#[cfg(any(target_arch = "x86_64", feature = "board-virt"))]
pub use attach::*;

use makepad_os_core::drv::DriverFlight;
use makepad_os_core::flight_ring::FlightRing;

/// The flight-ring source of the driver framework's records (`flight_format::event_tag`).
pub const FLIGHT_SOURCE: u16 = 0x4456;

static FLIGHT: FlightRing<256> = FlightRing::new();

/// The monotonic timeline every driver deadline and record uses.
pub fn now_ns() -> u64 {
    #[cfg(target_arch = "x86_64")]
    { crate::arch::x86_64::time::monotonic_ns() }
    #[cfg(target_arch = "aarch64")]
    { crate::arch::arm64::timer::monotonic_ns() }
}

/// Writes one record. Lock-free and allocation-free: interrupt handlers may call it. A nested
/// writer that laps an interrupted one loses its record, and the ring counts the loss.
pub fn record(flight: DriverFlight) {
    let _ = FLIGHT.push(flight.event(FLIGHT_SOURCE, now_ns()));
}

/// Writes a record another kernel source tagged itself (the executive's timers).
#[cfg(any(target_arch = "x86_64", all(feature = "board-rk3399", not(feature = "board-apple"))))]
pub fn record_event(event: makepad_os_core::flight_ring::FlightEvent) {
    let _ = FLIGHT.push(event);
}

#[cfg(any(target_arch = "x86_64", feature = "board-virt"))]
mod attach {
    use super::{record, FLIGHT};
    use makepad_os_core::drv::lifecycle::{DriverLifecycle, InitToken, LifecycleError};
    use makepad_os_core::drv::resources::{idle_census, validate_topology, DeviceDesc, ProbeOrder};
    use makepad_os_core::drv::DeviceId;
    use makepad_os_core::flight_format::split_event_tag;
    use makepad_os_core::flight_ring::FlightEvent;
    use makepad_os_core::hal::HalError;

    /// The newest records about `device`, oldest first, as many as `out` holds.
    pub fn recent(device: DeviceId, out: &mut [FlightEvent]) -> usize {
        let mut all = [FlightEvent::default(); 64];
        let n = FLIGHT.snapshot(&mut all);
        let ours = all[..n].iter().filter(|e| {
            let (source, _, detail) = split_event_tag(e.tag);
            source == super::FLIGHT_SOURCE && detail == device.0
        });
        let skip = ours.clone().count().saturating_sub(out.len());
        let mut count = 0;
        for (slot, event) in out.iter_mut().zip(ours.skip(skip)) {
            *slot = *event;
            count += 1;
        }
        count
    }

    /// Validates this boot's attachments together and orders them providers-first. A refused
    /// topology attaches none of them, and the console names the device that broke it.
    pub fn plan<const N: usize>(what: &str, devices: &[DeviceDesc<'_>]) -> Option<ProbeOrder<N>> {
        match validate_topology::<N>(devices, &[]) {
            Ok(order) => {
                let census = idle_census(devices);
                kprintln!("[drv] {}: {} attached by contract, {} interrupt-driven, {} synchronous, {} idle pollers ({}/s, {} ppm)",
                    what, devices.len(), census.interrupt_driven, census.synchronous, census.idle_pollers,
                    census.idle_wakeups_per_s, census.idle_cpu_ppm);
                Some(order)
            }
            Err(e) => {
                kprintln!("[drv] {}: topology refused, nothing attached: {:?}", what, e);
                None
            }
        }
    }

    fn refused(lifecycle: &DriverLifecycle, e: LifecycleError) -> HalError {
        record(lifecycle.flight());
        match e {
            LifecycleError::ResetBudgetExhausted { .. } => HalError::Io,
            _ => HalError::AlreadyMapped,
        }
    }

    /// `Unbound`/`Detached` → `Probing` → `Initializing` for a device discovery already found:
    /// the token's generation is the one its DMA leases, IRQ routes and power lease carry.
    pub fn probe(lifecycle: &DriverLifecycle) -> Result<InitToken, HalError> {
        let token = lifecycle.begin_probe().map_err(|e| refused(lifecycle, e))?;
        let init = lifecycle.probe_passed(token).map_err(|e| refused(lifecycle, e))?;
        record(lifecycle.flight());
        Ok(init)
    }

    /// `Initializing` → `Active`: the device takes work under `init`'s generation. Later
    /// transitions name the generation, so the active token is not kept.
    pub fn activate(lifecycle: &DriverLifecycle, init: InitToken) -> Result<(), HalError> {
        let _active = lifecycle.activate(init).map_err(|e| refused(lifecycle, e))?;
        record(lifecycle.flight());
        Ok(())
    }
}
