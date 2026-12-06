//! VirtIO input device: keys, buttons and pointer motion as `VirtioInputEvent`s.
//!
//! The device fills 8-byte buffers of the event queue, one event each. The interrupt handler
//! moves what came back into a 256-event ring and hands the buffers out again, so events are
//! kept while nobody asks for them; `poll_events` takes them from the ring. When the ring is
//! full the buffers stay with the driver, the device runs out of them and keeps further events
//! on its side: nothing is dropped here, and the next `poll_events` starts the flow again.
//!
//! All memory is the driver's own, allocated once at start (two queue pages and one page of
//! buffers). Neither the interrupt handler nor `poll_events` allocates or sleeps.
//!
//! Cost per event: 8 bytes copied twice, and one device notification per batch.

use super::{hook_irq, VirtioMmio};
use crate::arch::x86_64::apic::PlatformIrqController;
use crate::arch::x86_64::KLock;
use crate::mm::{self, phys_to_virt};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use makepad_os_core::abi::{BootInfo, VirtioInputEvent, VIRTIO_ID_INPUT};
use makepad_os_core::hal::{HalError, IrqController, PhysAddr};
use makepad_os_core::virtio::{
    driver_ack_interrupt, driver_negotiate, driver_reset, driver_set_queue, driver_start, reg, DescBuf, DriverQueue, MmioBus, INPUT_EVENT_LEN, INPUT_QUEUE_EVENT, INPUT_QUEUE_STATUS, QUEUE_SIZE,
};

/// One buffer per descriptor of the event queue.
const EVENT_BUFS: u64 = QUEUE_SIZE as u64;
const RING_LEN: usize = 256;
const _: () = assert!(RING_LEN.is_power_of_two() && EVENT_BUFS as usize * INPUT_EVENT_LEN <= mm::PAGE_SIZE as usize);

/// The queue's side of the driver: whoever holds the lock may take used buffers and post them.
struct Input {
    bus: VirtioMmio,
    events: DriverQueue,
    /// Bound and given to the device, never used: this driver reports no LED state.
    _status: DriverQueue,
    buf_phys: u64,
}

/// Events between the queue and `poll_events`: written by the holder of `INPUT`, read by the
/// holder of `POLL`, so each side is one at a time and the two never wait for each other.
struct EventRing {
    slots: UnsafeCell<[VirtioInputEvent; RING_LEN]>,
    head: AtomicUsize, // next event `poll_events` takes (free-running)
    tail: AtomicUsize, // next slot the queue's side fills (free-running)
}

unsafe impl Sync for EventRing {}

static INPUT: KLock<Option<Input>> = KLock::new(None);
static POLL: KLock<()> = KLock::new(());
static RING: EventRing = EventRing { slots: UnsafeCell::new([VirtioInputEvent { event_type: 0, code: 0, value: 0 }; RING_LEN]), head: AtomicUsize::new(0), tail: AtomicUsize::new(0) };
static UP: AtomicBool = AtomicBool::new(false);
static MMIO_BASE: AtomicU64 = AtomicU64::new(0);
static GSI: AtomicU32 = AtomicU32::new(u32::MAX);
/// Buffers the driver holds back because the ring was full when they came in.
static HELD_BACK: AtomicBool = AtomicBool::new(false);

/// Moves the events the device handed back into the ring and gives their buffers out again.
/// Stops at a full ring: what is left stays in the used ring until the next call.
fn pump(input: &mut Input) {
    let mut posted = false;
    loop {
        let tail = RING.tail.load(Ordering::Relaxed);
        if tail.wrapping_sub(RING.head.load(Ordering::Acquire)) == RING_LEN {
            HELD_BACK.store(true, Ordering::Release);
            break;
        }
        let Some((head, written)) = input.events.pop_used() else {
            HELD_BACK.store(false, Ordering::Release);
            break;
        };
        let addr = input.events.desc_addr(head);
        let index = addr.wrapping_sub(input.buf_phys) / INPUT_EVENT_LEN as u64;
        if addr < input.buf_phys || index >= EVENT_BUFS || addr % INPUT_EVENT_LEN as u64 != input.buf_phys % INPUT_EVENT_LEN as u64 {
            continue; // not one of ours: a broken device, and nothing to post again
        }
        if written as usize >= INPUT_EVENT_LEN {
            let mut bytes = [0u8; INPUT_EVENT_LEN];
            unsafe { core::ptr::copy_nonoverlapping(phys_to_virt(addr), bytes.as_mut_ptr(), INPUT_EVENT_LEN) };
            unsafe { (*RING.slots.get())[tail % RING_LEN] = VirtioInputEvent::from_le_bytes(bytes) };
            RING.tail.store(tail.wrapping_add(1), Ordering::Release);
        }
        input.events.add_chain(&[DescBuf { addr, len: INPUT_EVENT_LEN as u32, device_writes: true }]);
        posted = true;
    }
    if posted {
        input.bus.write32(reg::QUEUE_NOTIFY, INPUT_QUEUE_EVENT);
    }
}

fn irq() {
    let base = MMIO_BASE.load(Ordering::Acquire);
    if base != 0 {
        driver_ack_interrupt(&VirtioMmio::at(base));
    }
    if let Some(input) = INPUT.lock().as_mut().filter(|_| is_up()) {
        pump(input);
    }
    // A thread waiting for events sleeps on the word all input devices share.
    super::input::notify();
}

/// Finds and starts the input device, with every event buffer handed to it.
pub fn init(bi: &BootInfo) -> Result<(), HalError> {
    let (bus, gsi) = VirtioMmio::find(bi, VIRTIO_ID_INPUT)?;
    driver_negotiate(&bus, VIRTIO_ID_INPUT, 0)?;
    let mut frames = [PhysAddr(0); 3];
    let mut have = 0;
    let started = (|| {
        for frame in frames.iter_mut() {
            *frame = mm::alloc_zeroed_frame().ok_or(HalError::OutOfMemory)?;
            have += 1;
        }
        let [event_queue, status_queue, bufs] = frames.map(|f| f.0);
        let mut input = unsafe { Input { bus, events: DriverQueue::bind(phys_to_virt(event_queue)), _status: DriverQueue::bind(phys_to_virt(status_queue)), buf_phys: bufs } };
        driver_set_queue(&bus, INPUT_QUEUE_EVENT, event_queue)?;
        driver_set_queue(&bus, INPUT_QUEUE_STATUS, status_queue)?;
        for i in 0..EVENT_BUFS {
            input.events.add_chain(&[DescBuf { addr: bufs + i * INPUT_EVENT_LEN as u64, len: INPUT_EVENT_LEN as u32, device_writes: true }]).ok_or(HalError::Io)?;
        }
        MMIO_BASE.store(bus.base, Ordering::Release);
        hook_irq(gsi, irq)?;
        Ok(input)
    })();
    let input = match started {
        Ok(input) => input,
        Err(e) => {
            driver_reset(&bus);
            MMIO_BASE.store(0, Ordering::Release);
            for &frame in &frames[..have] {
                let _ = mm::free_order(frame, 0);
            }
            return Err(e);
        }
    };
    GSI.store(gsi, Ordering::Release);
    *INPUT.lock() = Some(input);
    // Up before the device starts: an event's interrupt right after the notify must pump.
    UP.store(true, Ordering::Release);
    driver_start(&bus);
    bus.write32(reg::QUEUE_NOTIFY, INPUT_QUEUE_EVENT);
    Ok(())
}

pub fn is_up() -> bool {
    UP.load(Ordering::Acquire)
}

/// Resets the device and masks its interrupt (kexec): the device forgets the event buffers,
/// so it cannot write into memory the next kernel owns.
pub fn quiesce() {
    UP.store(false, Ordering::Release);
    let base = MMIO_BASE.swap(0, Ordering::AcqRel);
    if base != 0 {
        driver_reset(&VirtioMmio::at(base));
        PlatformIrqController.disable(GSI.load(Ordering::Acquire));
    }
}

/// Copies the oldest waiting events to `out` and returns how many. Never waits.
pub fn poll_events(out: &mut [VirtioInputEvent]) -> usize {
    if !is_up() {
        return 0;
    }
    let _one_reader = POLL.lock();
    let mut n = 0;
    loop {
        let head = RING.head.load(Ordering::Relaxed);
        let take = RING.tail.load(Ordering::Acquire).wrapping_sub(head).min(out.len() - n);
        for i in 0..take {
            out[n + i] = unsafe { (*RING.slots.get())[head.wrapping_add(i) % RING_LEN] };
        }
        RING.head.store(head.wrapping_add(take), Ordering::Release);
        n += take;
        if !HELD_BACK.load(Ordering::Acquire) {
            return n;
        }
        // Buffers were held back for want of room. No interrupt comes for events the device
        // has handed over already, so they are moved up from here: the ring fills again (and
        // the next round takes from it) or the buffers run out (and nothing is held back).
        if let Some(input) = INPUT.lock().as_mut() {
            pump(input);
        }
        if n == out.len() {
            return n;
        }
    }
}

/// Event buffers the device holds, for the self-test: all of them on an idle device.
#[cfg(feature = "selftest")]
pub fn buffers_out() -> usize {
    INPUT.lock().as_ref().map_or(0, |input| QUEUE_SIZE - input.events.num_free())
}
