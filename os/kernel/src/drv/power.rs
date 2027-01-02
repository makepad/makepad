//! Power authority and thermal governance: `makepad_os_core::drv::power` bound to the boards.
//!
//! Device power leases ([`acquire`], [`release`]) go through one `PowerDomainGraph`, so a
//! device is attached only on a domain known to be on, and a domain whose switch failed blocks
//! its dependants until it is settled. The virtual platforms have one always-on domain; the
//! kernel holds its own lease on it, so devices coming and going never plan it off.
//!
//! The arm64 boards feed their package temperature (the Apple SMC, the RK3399 TSADC, the
//! Raspberry Pi 5 firmware) into a `ThermalGovernor` on every telemetry sample
//! ([`feed_package_temperature`]). The feed never blocks: a sample that finds the governor busy
//! is skipped and the next one counts. An absent or stale sensor never reads as 0 °C: it holds
//! the band at `Throttle`. Each band change writes a flight record and a console line. On Apple
//! Silicon every feed publishes the band's cap to the CPU cluster governor (`apple_cpu_dvfs`).

#[cfg(target_arch = "aarch64")]
pub use thermal::feed_package_temperature;

#[cfg(any(target_arch = "x86_64", feature = "board-virt"))]
pub use leases::{acquire, release, PLATFORM};

#[cfg(any(target_arch = "x86_64", feature = "board-virt"))]
mod leases {
    use super::super::record;
    use crate::arch::CurrentArch;
    use makepad_os_core::drv::power::{DomainSpec, PowerDomainGraph, PowerError, PowerLease, SwitchOutcome};
    use makepad_os_core::drv::resources::{DeviceId, Generation, PowerDomainId};
    use makepad_os_core::sync::IrqSpinLock;

    /// The platform's always-on domain: everything no power switch reaches, which on a virtual
    /// machine is every device.
    pub const PLATFORM: PowerDomainId = PowerDomainId(1);
    const DOMAINS: [DomainSpec; 1] = [DomainSpec { id: PLATFORM, parents: [None, None] }];
    /// The kernel's own hold on the always-on domain.
    const KERNEL: DeviceId = DeviceId(0);

    /// Cold path only: attach, detach and recovery.
    static GRAPH: IrqSpinLock<Option<PowerDomainGraph<4>>, CurrentArch> = IrqSpinLock::new(None);

    fn with<R>(f: impl FnOnce(&mut PowerDomainGraph<4>) -> Result<R, PowerError>) -> Result<R, PowerError> {
        let mut slot = GRAPH.lock();
        let graph = match &mut *slot {
            Some(graph) => graph,
            empty => {
                let mut graph = PowerDomainGraph::new(&DOMAINS)?;
                let (_kernel, plan) = graph.acquire(PLATFORM, KERNEL, Generation::ZERO)?;
                // Always on: there is no switch to throw, and the readback is "on".
                for &domain in plan.as_slice() {
                    graph.confirm(domain, SwitchOutcome::On)?;
                }
                empty.insert(graph)
            }
        };
        f(graph)
    }

    /// Holds `domain` for `owner`'s `generation`. Refused while the domain is uncertain or
    /// switching.
    pub fn acquire(domain: PowerDomainId, owner: DeviceId, generation: Generation) -> Result<PowerLease, PowerError> {
        with(|graph| {
            let (lease, plan) = graph.acquire(domain, owner, generation)?;
            // Only the always-on domain exists, and the kernel's hold keeps it on.
            if !plan.is_empty() {
                let _ = graph.release(lease);
                return Err(PowerError::InTransition(domain));
            }
            if let Some(flight) = graph.flight(domain, owner) {
                record(flight);
            }
            Ok(lease)
        })
    }

    /// Ends a hold. The owner quiesced its hardware first.
    pub fn release(lease: PowerLease) -> Result<(), PowerError> {
        let (domain, owner) = (lease.domain(), lease.owner());
        with(|graph| {
            graph.release(lease)?;
            if let Some(flight) = graph.flight(domain, owner) {
                record(flight);
            }
            Ok(())
        })
    }
}

#[cfg(target_arch = "aarch64")]
mod thermal {
    use super::super::record;
    use crate::arch::arm64::Arm64;
    use makepad_os_core::drv::power::{OperatingPoint, SensorSource, SensorValidity, ThermalGovernor, ThermalPolicy, ThermalReading};
    use makepad_os_core::drv::resources::DeviceId;
    use makepad_os_core::sync::IrqSpinLock;

    /// The package sensor's id in flight records.
    const SENSOR: DeviceId = DeviceId(0x0002_0001);

    /// Operating-point caps are per mille of the domain's fastest point; each board's DVFS owner
    /// maps them onto its own table.
    const THROTTLE_CAP: OperatingPoint = OperatingPoint(600);
    const EMERGENCY_CAP: OperatingPoint = OperatingPoint(250);

    /// Apple M4: the SMC's hottest die sensor; the kernel's own hot warning starts at 90 °C.
    #[cfg(feature = "board-apple")]
    const POLICY: ThermalPolicy = ThermalPolicy {
        warm_mc: 80_000, throttle_mc: 95_000, emergency_mc: 105_000, hysteresis_mc: 4_000, max_age_ns: 10_000_000_000,
        warm_cap: None, throttle_cap: THROTTLE_CAP, emergency_cap: EMERGENCY_CAP,
    };
    /// RK3399: the TSADC CPU channel, whose hardware shutdown is armed at 120 °C.
    #[cfg(all(feature = "board-rk3399", not(feature = "board-apple")))]
    const POLICY: ThermalPolicy = ThermalPolicy {
        warm_mc: 75_000, throttle_mc: 95_000, emergency_mc: 110_000, hysteresis_mc: 4_000, max_age_ns: 10_000_000_000,
        warm_cap: None, throttle_cap: THROTTLE_CAP, emergency_cap: EMERGENCY_CAP,
    };
    /// Raspberry Pi 5: the firmware's SoC temperature, which it throttles itself from 85 °C.
    #[cfg(not(any(feature = "board-apple", feature = "board-rk3399")))]
    const POLICY: ThermalPolicy = ThermalPolicy {
        warm_mc: 70_000, throttle_mc: 80_000, emergency_mc: 85_000, hysteresis_mc: 3_000, max_age_ns: 10_000_000_000,
        warm_cap: None, throttle_cap: THROTTLE_CAP, emergency_cap: EMERGENCY_CAP,
    };

    struct Governed {
        governor: ThermalGovernor,
        reported: bool,
    }

    static GOVERNOR: IrqSpinLock<Option<Governed>, Arm64> = IrqSpinLock::new(None);

    /// One package temperature sample taken at `sampled_at_ns` (`i32::MIN`: the board has no
    /// valid reading). Never blocks.
    pub fn feed_package_temperature(millicelsius: i32, sampled_at_ns: u64, now_ns: u64) {
        let Some(mut slot) = GOVERNOR.try_lock() else { return };
        let governed = match &mut *slot {
            Some(governed) => governed,
            empty => match ThermalGovernor::new(POLICY) {
                Ok(governor) => empty.insert(Governed { governor, reported: false }),
                Err(_) => return,
            },
        };
        let valid = if millicelsius == i32::MIN { SensorValidity::Absent } else { SensorValidity::Valid };
        let reading = ThermalReading { millicelsius, valid, source: SensorSource::Die, sampled_at_ns };
        let before = governed.governor.band();
        let decision = governed.governor.update(reading, now_ns);
        // Published under the lock, so two feeds cannot leave the older cap behind.
        #[cfg(feature = "board-apple")]
        crate::arch::arm64::apple_cpu_dvfs::set_thermal_cap(decision.cap.map(|c| c.0));
        if decision.band == before && governed.reported {
            return;
        }
        governed.reported = true;
        record(governed.governor.flight(SENSOR));
        drop(slot);
        let withdrawn = if decision.withdraw_guarantees { ", guarantees withdrawn" } else { "" };
        match reading.temperature() {
            Some(mc) => kprintln!("[thermal] package {:?} -> {:?} at {}.{} C ({:?}), cap {:?}{}", before, decision.band, mc / 1000,
                (mc % 1000).abs() / 100, decision.cause, decision.cap.map(|c| c.0), withdrawn),
            None => kprintln!("[thermal] package {:?} -> {:?}: no valid reading ({:?}), cap {:?}{}", before, decision.band,
                decision.cause, decision.cap.map(|c| c.0), withdrawn),
        }
    }
}
