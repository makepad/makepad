//! The Hyper-V guest interface ("Hv#1"), from Microsoft's Hypervisor Top Level Functional
//! Specification: the CPUID leaves and synthetic MSRs Windows uses for its clock, its timer
//! frequencies and cheap APIC access.
//!
//! Reference time counts 100 ns units. A guest computes it without an exit from its own TSC and
//! the scale and offset in the reference TSC page. The clock stands still in a saved machine:
//! [`HyperV::resume`] picks an offset that continues from the saved time, so a restored guest
//! sees no jump, and gives the page a new sequence number, so a read the snapshot interrupted
//! starts over.
//!
//! No hypercall is offered: the hypercall page answers every call with "invalid code".

use std::sync::atomic::{fence, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::guest_mem::GuestMemory;
use crate::irqchip::{LAPIC_EOI, LAPIC_ICR_LO, LAPIC_TIMER_HZ, LAPIC_TPR};
use crate::snapshot::{SaveState, SnapError, StateReader};
use makepad_os_core::hv::HV_MAX_VCPUS_PER_VM;

pub const LEAF_FIRST: u32 = 0x4000_0000;
pub const LEAF_LAST: u32 = 0x4000_0006;

pub const MSR_GUEST_OS_ID: u32 = 0x4000_0000;
pub const MSR_HYPERCALL: u32 = 0x4000_0001;
pub const MSR_VP_INDEX: u32 = 0x4000_0002;
pub const MSR_TIME_REF_COUNT: u32 = 0x4000_0020;
pub const MSR_REFERENCE_TSC: u32 = 0x4000_0021;
pub const MSR_TSC_FREQUENCY: u32 = 0x4000_0022;
pub const MSR_APIC_FREQUENCY: u32 = 0x4000_0023;
pub const MSR_EOI: u32 = 0x4000_0070;
pub const MSR_ICR: u32 = 0x4000_0071;
pub const MSR_TPR: u32 = 0x4000_0072;
pub const MSR_VP_ASSIST_PAGE: u32 = 0x4000_0073;

const ENABLE: u64 = 1;
const LOCKED: u64 = 1 << 1;
const PAGE: u64 = 0x1000;
const REFERENCE_HZ: u128 = 10_000_000;
/// `mov eax, 2; ret`: HV_STATUS_INVALID_HYPERCALL_CODE.
const HYPERCALL_CODE: [u8; 6] = [0xB8, 2, 0, 0, 0, 0xC3];

/// The time stamp counter as the guest reads it, and its rate.
#[derive(Clone)]
pub struct GuestTsc {
    pub read: Arc<dyn Fn() -> u64 + Send + Sync>,
    pub hz: u64,
}

struct State {
    guest_os_id: u64,
    hypercall: u64,
    reference_page: u64,
    sequence: u32,
    assist_pages: [u64; HV_MAX_VCPUS_PER_VM],
    /// Reference time minus the scaled TSC, while the clock runs.
    offset: u64,
    /// The reference time of a clock that stands still.
    stopped_at: Option<u64>,
    mem: GuestMemory,
}

pub struct HyperV {
    tsc: GuestTsc,
    scale: u64,
    vcpus: u32,
    phys_bits: u32,
    state: Mutex<State>,
}

/// The local APIC register behind an enlightened MSR.
pub fn apic_register(msr: u32) -> Option<u64> {
    match msr {
        MSR_EOI => Some(LAPIC_EOI),
        MSR_ICR => Some(LAPIC_ICR_LO),
        MSR_TPR => Some(LAPIC_TPR),
        _ => None,
    }
}

/// TSC ticks to reference time, as a 64.64 fixed-point factor. `None` for a TSC that is not
/// faster than the reference clock.
fn scale(hz: u64) -> Option<u64> {
    u64::try_from((REFERENCE_HZ << 64).checked_div(u128::from(hz))?).ok()
}

impl HyperV {
    /// The clock stands at zero until [`Self::resume`].
    pub fn new(tsc: GuestTsc, vcpus: u32, phys_bits: u32) -> Option<Self> {
        let state = State {
            guest_os_id: 0, hypercall: 0, reference_page: 0, sequence: 0, assist_pages: [0; HV_MAX_VCPUS_PER_VM],
            offset: 0, stopped_at: Some(0), mem: GuestMemory::new(),
        };
        Some(Self { scale: scale(tsc.hz)?, tsc, vcpus, phys_bits, state: Mutex::new(state) })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn connect(&mut self, mem: &mut GuestMemory) {
        self.state().mem = mem.shared_view();
    }

    /// Starts the clock where it stood. Call it when guest time starts, before any vCPU runs.
    pub fn resume(&self) {
        let mut s = self.state();
        if let Some(at) = s.stopped_at.take() {
            s.offset = at.wrapping_sub(self.scaled_tsc());
            self.publish(&mut s);
        }
    }

    fn scaled_tsc(&self) -> u64 {
        ((u128::from((self.tsc.read)()) * u128::from(self.scale)) >> 64) as u64
    }

    fn time(&self, s: &State) -> u64 {
        s.stopped_at.unwrap_or_else(|| self.scaled_tsc().wrapping_add(s.offset))
    }

    /// Reference time now, in 100 ns units.
    pub fn reference_time(&self) -> u64 {
        self.time(&self.state())
    }

    /// Writes the reference TSC page, if the guest enabled it. Sequence 0 sends a reader to the
    /// MSR while the rest changes. A page outside RAM is the guest's loss.
    fn publish(&self, s: &mut State) {
        if s.reference_page & ENABLE == 0 || s.stopped_at.is_some() {
            return;
        }
        let page = s.reference_page & !(PAGE - 1);
        s.sequence = match s.sequence.wrapping_add(1) {
            0 | u32::MAX => 1,
            next => next,
        };
        let _ = s.mem.write_u32(page, 0);
        fence(Ordering::Release);
        let _ = s.mem.write_u64(page + 8, self.scale);
        let _ = s.mem.write_u64(page + 16, s.offset);
        fence(Ordering::Release);
        let _ = s.mem.write_u32(page, s.sequence);
    }

    /// EAX, EBX, ECX and EDX of a hypervisor leaf.
    pub fn cpuid(&self, leaf: u32) -> Option<[u32; 4]> {
        const REFERENCE_COUNTER: u32 = 1 << 1;
        const APIC_MSRS: u32 = 1 << 4;
        const HYPERCALL_MSRS: u32 = 1 << 5;
        const VP_INDEX: u32 = 1 << 6;
        const REFERENCE_TSC: u32 = 1 << 9;
        const FREQUENCY_MSRS: u32 = 1 << 11;
        const FREQUENCIES_AVAILABLE: u32 = 1 << 8;
        const USE_APIC_MSRS: u32 = 1 << 3;
        const RELAXED_TIMING: u32 = 1 << 5;
        let name = |at: usize| u32::from_le_bytes(std::array::from_fn(|i| b"Microsoft Hv"[at + i]));
        Some(match leaf {
            0x4000_0000 => [LEAF_LAST, name(0), name(4), name(8)],
            0x4000_0001 => [u32::from_le_bytes(*b"Hv#1"), 0, 0, 0],
            0x4000_0002 => [1, 10 << 16, 0, 0], // build 1 of version 10.0
            0x4000_0003 => [
                REFERENCE_COUNTER | APIC_MSRS | HYPERCALL_MSRS | VP_INDEX | REFERENCE_TSC | FREQUENCY_MSRS,
                0, 0, FREQUENCIES_AVAILABLE,
            ],
            // Never report a long spin. No hypercall is recommended: none exists.
            0x4000_0004 => [USE_APIC_MSRS | RELAXED_TIMING, u32::MAX, self.phys_bits & 0x7F, 0],
            0x4000_0005 => [HV_MAX_VCPUS_PER_VM as u32, self.vcpus, 0, 0],
            0x4000_0006 => [0; 4],
            _ => return None,
        })
    }

    /// `None` for an MSR this interface does not have, or one of [`apic_register`]'s.
    pub fn msr_read(&self, vcpu: usize, msr: u32) -> Option<u64> {
        let s = self.state();
        Some(match msr {
            MSR_GUEST_OS_ID => s.guest_os_id,
            MSR_HYPERCALL => s.hypercall,
            MSR_VP_INDEX => vcpu as u64,
            MSR_TIME_REF_COUNT => self.time(&s),
            MSR_REFERENCE_TSC => s.reference_page,
            MSR_TSC_FREQUENCY => self.tsc.hz,
            MSR_APIC_FREQUENCY => LAPIC_TIMER_HZ,
            MSR_VP_ASSIST_PAGE => *s.assist_pages.get(vcpu)?,
            _ => return None,
        })
    }

    /// `false` for an MSR this interface does not have or that is read-only.
    pub fn msr_write(&self, vcpu: usize, msr: u32, value: u64) -> bool {
        let mut s = self.state();
        match msr {
            MSR_GUEST_OS_ID => {
                s.guest_os_id = value;
                if value == 0 {
                    s.hypercall &= !ENABLE;
                }
            }
            MSR_HYPERCALL => {
                if s.hypercall & LOCKED == 0 {
                    // A guest that has not said who it is gets no hypercall page.
                    s.hypercall = if s.guest_os_id == 0 { value & !ENABLE } else { value };
                    if s.hypercall & ENABLE != 0 {
                        let page = value & !(PAGE - 1);
                        let _ = s.mem.fill(page, PAGE, 0);
                        let _ = s.mem.write_bytes(page, &HYPERCALL_CODE);
                    }
                }
            }
            MSR_REFERENCE_TSC => {
                s.reference_page = value;
                if value & ENABLE != 0 {
                    let _ = s.mem.fill(value & !(PAGE - 1), PAGE, 0);
                }
                self.publish(&mut s);
            }
            MSR_VP_ASSIST_PAGE => {
                let Some(page) = s.assist_pages.get_mut(vcpu) else { return false };
                *page = value;
                if value & ENABLE != 0 {
                    let _ = s.mem.fill(value & !(PAGE - 1), PAGE, 0);
                }
            }
            _ => return false,
        }
        true
    }
}

impl SaveState for HyperV {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        let s = self.state();
        self.tsc.hz.save(out)?;
        s.guest_os_id.save(out)?;
        s.hypercall.save(out)?;
        s.reference_page.save(out)?;
        s.sequence.save(out)?;
        s.assist_pages.save(out)?;
        self.time(&s).save(out)
    }

    /// The guest keeps the frequency it was told. A host whose TSC runs at another rate
    /// cannot continue its clock.
    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        const CALIBRATION_ERROR: u64 = 1000; // one part in
        let hz: u64 = r.read()?;
        if hz.abs_diff(self.tsc.hz) > self.tsc.hz / CALIBRATION_ERROR {
            return Err(SnapError::Layout);
        }
        self.tsc.hz = hz;
        self.scale = scale(hz).ok_or(SnapError::Invalid)?;
        let mut s = self.state();
        s.guest_os_id.load(r)?;
        s.hypercall.load(r)?;
        s.reference_page.load(r)?;
        s.sequence.load(r)?;
        s.assist_pages.load(r)?;
        s.stopped_at = Some(r.read()?);
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::guest_mem::RamLayout;
    use std::sync::atomic::AtomicU64;

    pub const TSC_HZ: u64 = 3_000_000_000;
    const PAGE_GPA: u64 = 0x5000;

    /// A TSC the test moves by hand.
    pub fn manual_tsc(start: u64) -> (GuestTsc, Arc<AtomicU64>) {
        let ticks = Arc::new(AtomicU64::new(start));
        let read = ticks.clone();
        (GuestTsc { read: Arc::new(move || read.load(Ordering::Relaxed)), hz: TSC_HZ }, ticks)
    }

    /// What a guest computes from the page, or `None` when it must ask the MSR.
    pub fn page_time(mem: &GuestMemory, page: u64, tsc: u64) -> Option<u64> {
        let sequence = mem.read_u32(page).unwrap();
        let (scale, offset) = (mem.read_u64(page + 8).unwrap(), mem.read_u64(page + 16).unwrap());
        (sequence != 0).then(|| (((u128::from(tsc) * u128::from(scale)) >> 64) as u64).wrapping_add(offset))
    }

    #[test]
    fn leaves_name_the_interface_and_offer_only_what_exists() {
        let hv = HyperV::new(manual_tsc(0).0, 4, 48).unwrap();
        let [max, b, c, d] = hv.cpuid(LEAF_FIRST).unwrap();
        assert_eq!((max, [b, c, d].map(u32::to_le_bytes).concat()), (LEAF_LAST, b"Microsoft Hv".to_vec()));
        assert_eq!(hv.cpuid(0x4000_0001).unwrap()[0].to_le_bytes(), *b"Hv#1");
        let [features, _, _, misc] = hv.cpuid(0x4000_0003).unwrap();
        assert_eq!((features, misc), (0xA72, 0x100));
        assert_eq!(hv.cpuid(0x4000_0004).unwrap(), [0x28, u32::MAX, 48, 0]);
        assert_eq!(hv.cpuid(0x4000_0005).unwrap()[..2], [HV_MAX_VCPUS_PER_VM as u32, 4]);
        assert!(hv.cpuid(0x4000_0006).is_some() && hv.cpuid(0x4000_0007).is_none());
        assert_eq!(hv.msr_read(3, MSR_VP_INDEX), Some(3));
        assert_eq!(hv.msr_read(0, MSR_TSC_FREQUENCY), Some(TSC_HZ));
        assert_eq!(hv.msr_read(0, MSR_APIC_FREQUENCY), Some(LAPIC_TIMER_HZ));
        assert!(!hv.msr_write(0, MSR_TSC_FREQUENCY, 1) && !hv.msr_write(0, MSR_TIME_REF_COUNT, 1));
        assert_eq!(hv.msr_read(0, 0x4000_0090), None, "no synthetic interrupt controller");
        assert!(HyperV::new(GuestTsc { read: Arc::new(|| 0), hz: 1_000_000 }, 1, 48).is_none());
    }

    #[test]
    fn hypercall_page_needs_an_identity_and_honours_the_lock() {
        let mut mem = GuestMemory::with_layout(&RamLayout::for_ram_bytes(0));
        let mut hv = HyperV::new(manual_tsc(0).0, 1, 48).unwrap();
        hv.connect(&mut mem);
        hv.msr_write(0, MSR_HYPERCALL, PAGE_GPA | ENABLE);
        assert_eq!(hv.msr_read(0, MSR_HYPERCALL), Some(PAGE_GPA));
        hv.msr_write(0, MSR_GUEST_OS_ID, 0x0001_0A00_0000_4A61);
        hv.msr_write(0, MSR_HYPERCALL, PAGE_GPA | LOCKED | ENABLE);
        let mut code = [0; 6];
        mem.read_bytes(PAGE_GPA, &mut code).unwrap();
        assert_eq!(code, HYPERCALL_CODE);
        hv.msr_write(0, MSR_HYPERCALL, 0);
        assert_eq!(hv.msr_read(0, MSR_HYPERCALL), Some(PAGE_GPA | LOCKED | ENABLE));
        // Pages outside RAM are refused quietly.
        assert!(hv.msr_write(0, MSR_REFERENCE_TSC, !0) && hv.msr_write(0, MSR_VP_ASSIST_PAGE, !0));
        assert!(!hv.msr_write(HV_MAX_VCPUS_PER_VM, MSR_VP_ASSIST_PAGE, 1));
    }

    #[test]
    fn reference_time_continues_across_a_restore() {
        let mut mem = GuestMemory::with_layout(&RamLayout::for_ram_bytes(0));
        let (tsc, ticks) = manual_tsc(77 * TSC_HZ);
        let mut hv = HyperV::new(tsc.clone(), 1, 48).unwrap();
        hv.connect(&mut mem);
        assert_eq!(hv.reference_time(), 0);
        hv.resume();
        hv.msr_write(0, MSR_REFERENCE_TSC, PAGE_GPA | ENABLE);
        ticks.fetch_add(5 * TSC_HZ, Ordering::Relaxed);
        let before = hv.msr_read(0, MSR_TIME_REF_COUNT).unwrap();
        assert!(before.abs_diff(50_000_000) <= 1, "{before}");
        assert_eq!(page_time(&mem, PAGE_GPA, (tsc.read)()), Some(before));
        let sequence = mem.read_u32(PAGE_GPA).unwrap();

        // An hour passes before the copy runs. Its clock must not see it.
        let mut copy = HyperV::new(tsc.clone(), 1, 48).unwrap();
        crate::snapshot::round_trip(&hv, &mut copy);
        ticks.fetch_add(3600 * TSC_HZ, Ordering::Relaxed);
        copy.connect(&mut mem);
        assert_eq!(copy.reference_time(), before);
        copy.resume();
        assert_ne!(mem.read_u32(PAGE_GPA).unwrap(), sequence);
        assert_eq!(page_time(&mem, PAGE_GPA, (tsc.read)()), Some(before));
        ticks.fetch_add(TSC_HZ, Ordering::Relaxed);
        let after = copy.reference_time();
        assert!((after - before).abs_diff(10_000_000) <= 1);
        assert_eq!(page_time(&mem, PAGE_GPA, (tsc.read)()), Some(after));
        copy.resume(); // only the first one counts
        assert_eq!(copy.reference_time(), after);

        let mut bytes = Vec::new();
        copy.save(&mut bytes).unwrap();
        let mut other = HyperV::new(GuestTsc { hz: TSC_HZ / 2, ..tsc }, 1, 48).unwrap();
        assert_eq!(other.load(&mut StateReader::new(&bytes)), Err(SnapError::Layout));
    }
}
