//! The VirtIO-MMIO devices the monitor gives the guest: a block device on a disk image, a
//! network device on the bridge, and an input device that hands on the events it is given. The
//! register block and the virtqueue walking are the shared code in `makepad_os_core::virtio`,
//! the same the kernel's drivers are tested against.
//!
//! Block requests run on a worker so a slow disk cannot keep a vCPU from receiving interrupts.
//! The network and input devices serve notifications directly on the notifying vCPU.

use crate::disk::DiskFile;
use makepad_os_core::abi::{VirtioInputEvent, VIRTIO_ID_BLK, VIRTIO_ID_INPUT, VIRTIO_ID_NET};
use makepad_os_core::net_proto::ETH_MAX_FRAME;
use makepad_os_core::virtio::{
    blk_serve, input_deliver, input_drain_status, reg, Chain, GuestMem, MmioDevice, MmioEffect, VirtioError, INPUT_QUEUE_EVENT, NET_HDR_LEN, NET_QUEUE_RX, NET_QUEUE_TX, SECTOR_SIZE,
    VIRTIO_BLK_F_FLUSH, VIRTIO_NET_F_MAC,
};
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex};

/// Device DMA must fit in a single KVM slot, even across a PCI address hole.
#[derive(Clone, Copy)]
pub struct RamSlot {
    pub ptr: *mut u8,
    pub len: usize,
}

#[derive(Clone, Copy)]
pub struct GuestRam {
    pub low: RamSlot,
    pub high: Option<(u64, RamSlot)>,
}

// Guest memory is shared with the running vCPUs by nature; devices touch only the buffers the
// guest handed them through a virtqueue.
unsafe impl Send for GuestRam {}
unsafe impl Sync for GuestRam {}

impl GuestMem for GuestRam {
    fn ptr(&self, gpa: u64, len: usize) -> Option<*mut u8> {
        let (slot, off) = match self.high {
            Some((base, slot)) if gpa >= base => (slot, gpa - base),
            _ => (self.low, gpa),
        };
        let off = usize::try_from(off).ok()?;
        // SAFETY: the slot's mapping outlives all device accesses and the full span fits.
        (off.checked_add(len)? <= slot.len).then(|| unsafe { slot.ptr.add(off) })
    }
}

#[test]
fn dma_spans_must_fit_one_ram_slot() {
    let mut low = [0u8; 8];
    let mut high = [0u8; 16];
    let base = 1u64 << 32;
    let ram = GuestRam {
        low: RamSlot { ptr: low.as_mut_ptr(), len: low.len() },
        high: Some((base, RamSlot { ptr: high.as_mut_ptr(), len: high.len() })),
    };
    assert_eq!(ram.ptr(0, 8), Some(low.as_mut_ptr()));
    assert_eq!(ram.ptr(base + 4, 12), Some(high[4..].as_mut_ptr()));
    for (at, len) in [(7, 2), (8, 1), (base - 1, 2), (base + 15, 2), (u64::MAX, 2)] {
        assert!(ram.ptr(at, len).is_none());
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Work {
    Idle,
    Pending,
    Active,
    Resetting,
    Stopped,
}

struct BlkState {
    mmio: MmioDevice,
    work: Work,
}

pub struct BlkDevice {
    state: Mutex<BlkState>,
    ready: Condvar,
}

impl BlkDevice {
    pub fn new(bytes: u64) -> Self {
        let sectors = bytes / SECTOR_SIZE as u64;
        let mmio = MmioDevice::new(VIRTIO_ID_BLK, VIRTIO_BLK_F_FLUSH, &sectors.to_le_bytes(), 1);
        Self { state: Mutex::new(BlkState { mmio, work: Work::Idle }), ready: Condvar::new() }
    }

    pub fn read(&self, offset: u64, len: usize) -> u64 {
        self.state.lock().unwrap().mmio.read(offset, len)
    }

    pub fn write(&self, offset: u64, len: usize, value: u64) {
        let mut state = self.state.lock().unwrap();
        // STATUS=0 acknowledges that no DMA can still touch the old queue or its buffers.
        if state.work == Work::Active && offset == reg::STATUS && len == 4 && value as u32 == 0 {
            state.work = Work::Resetting;
            return;
        }
        if matches!(state.work, Work::Resetting | Work::Stopped) && offset != reg::INTERRUPT_ACK {
            return;
        }
        match state.mmio.write(offset, len, value) {
            MmioEffect::Notify(0) if state.work == Work::Idle => {
                state.work = Work::Pending;
                self.ready.notify_one();
            }
            MmioEffect::Reset => state.work = Work::Idle,
            _ => {}
        }
    }

    pub fn stop(&self) {
        self.state.lock().unwrap().work = Work::Stopped;
        self.ready.notify_one();
    }

    fn next(&self, mem: &GuestRam) -> Option<Chain> {
        let mut state = self.state.lock().unwrap();
        loop {
            state = self.ready.wait_while(state, |s| s.work == Work::Idle).unwrap();
            if state.work == Work::Stopped {
                return None;
            }
            // Check for more requests and go idle under the same lock as QUEUE_NOTIFY.
            match state.mmio.queues[0].pop_avail(mem) {
                Ok(Some(chain)) => {
                    state.work = Work::Active;
                    return Some(chain);
                }
                Ok(None) => {}
                Err(e) => eprintln!("[makepad-kvm] virtio-blk: the guest's queue is broken ({e:?}); request not served"),
            }
            state.work = Work::Idle;
        }
    }

    fn finish(&self, mem: &GuestRam, head: u16, result: Result<u32, VirtioError>, pulse: impl FnOnce()) {
        let mut state = self.state.lock().unwrap();
        match state.work {
            Work::Resetting => {
                state.mmio.write(reg::STATUS, 4, 0);
                state.work = Work::Idle;
            }
            Work::Active => {
                // A notification during I/O is covered by the next look at the avail ring.
                state.work = Work::Pending;
                match result.and_then(|written| state.mmio.queues[0].push_used(mem, head, written)) {
                    Ok(()) => {
                        state.mmio.raise_used();
                        pulse();
                    }
                    Err(e) => eprintln!("[makepad-kvm] virtio-blk: the guest's queue is broken ({e:?}); request not served"),
                }
            }
            Work::Stopped => {}
            _ => unreachable!(),
        }
    }

    /// One worker owns the disk, so a flush is ordered with all other requests. The register
    /// lock is free throughout the file I/O, including while another vCPU acknowledges an IRQ.
    pub fn run(&self, mem: &GuestRam, mut disk: DiskFile, pulse: impl Fn()) {
        while let Some(chain) = self.next(mem) {
            let result = blk_serve(&chain, mem, &mut disk);
            self.finish(mem, chain.head, result, &pulse);
        }
    }
}

#[test]
fn block_notify_ack_and_reset_during_io() {
    use makepad_os_core::virtio::{
        DescBuf, DriverQueue, INT_USED_RING, QUEUE_AVAIL_OFFSET, QUEUE_MEM_LEN, QUEUE_SIZE, QUEUE_USED_OFFSET, STATUS_DRIVER_OK,
    };

    let mut page = [0u64; QUEUE_MEM_LEN / 8];
    let mem = GuestRam { low: RamSlot { ptr: page.as_mut_ptr().cast(), len: QUEUE_MEM_LEN }, high: None };
    // SAFETY: this aligned page is reserved for the queue and outlives both halves.
    let mut driver = unsafe { DriverQueue::bind(mem.low.ptr) };
    let dev = BlkDevice::new(4096);
    dev.write(reg::QUEUE_NUM, 4, QUEUE_SIZE as u64);
    dev.write(reg::QUEUE_DRIVER_LOW, 4, QUEUE_AVAIL_OFFSET as u64);
    dev.write(reg::QUEUE_DEVICE_LOW, 4, QUEUE_USED_OFFSET as u64);
    dev.write(reg::QUEUE_READY, 4, 1);
    dev.write(reg::STATUS, 4, u64::from(STATUS_DRIVER_OK));

    let first = driver.add_chain(&[DescBuf::default()]).unwrap();
    dev.write(reg::QUEUE_NOTIFY, 4, 0);
    assert_eq!(dev.next(&mem).unwrap().head, first);
    let second = driver.add_chain(&[DescBuf::default()]).unwrap();
    dev.write(reg::QUEUE_NOTIFY, 4, 0);
    let mut fired = false;
    dev.finish(&mem, first, Ok(1), || fired = true);
    assert!(fired);
    assert_eq!(driver.pop_used(), Some((first, 1)));
    assert_eq!(dev.next(&mem).unwrap().head, second);
    assert_eq!(dev.read(reg::INTERRUPT_STATUS, 4), u64::from(INT_USED_RING));
    dev.write(reg::INTERRUPT_ACK, 4, u64::from(INT_USED_RING));
    assert_eq!(dev.read(reg::INTERRUPT_STATUS, 4), 0);
    dev.write(reg::STATUS, 4, 0);
    assert_ne!(dev.read(reg::STATUS, 4), 0);
    dev.finish(&mem, second, Ok(1), || panic!("stale completion"));
    assert_eq!(dev.read(reg::STATUS, 4), 0);
    assert_eq!(driver.pop_used(), None);
    dev.stop();
    assert!(dev.next(&mem).is_none());
}

/// Frames for the guest that wait for a receive buffer. Beyond this many the oldest goes:
/// the protocols carried repeat what is lost.
const NET_BACKLOG: usize = 1024;

pub struct NetDevice {
    mmio: MmioDevice,
    backlog: VecDeque<Vec<u8>>,
    dropped: u64,
}

impl NetDevice {
    pub fn new(mac: [u8; 6]) -> Self {
        Self { mmio: MmioDevice::new(VIRTIO_ID_NET, VIRTIO_NET_F_MAC, &mac, 2), backlog: VecDeque::new(), dropped: 0 }
    }

    pub fn read(&self, offset: u64, len: usize) -> u64 {
        self.mmio.read(offset, len)
    }

    /// Moves backlog frames into the guest's receive buffers while there are both.
    fn fill_rx(&mut self, mem: &GuestRam) -> Result<bool, VirtioError> {
        let mut delivered = false;
        while self.mmio.is_live() && !self.backlog.is_empty() {
            let Some(chain) = self.mmio.queues[NET_QUEUE_RX as usize].pop_avail(mem)? else { break };
            let Some(frame) = self.backlog.pop_front() else { break };
            // virtio_net_hdr_v1: all zero but `num_buffers` = 1, then the frame.
            let mut packet = vec![0u8; NET_HDR_LEN];
            packet[10] = 1;
            packet.extend_from_slice(&frame);
            let mut at = 0;
            for buf in chain.bufs().iter().filter(|b| b.device_writes) {
                let n = (buf.len as usize).min(packet.len() - at);
                mem.write(buf.addr, &packet[at..at + n])?;
                at += n;
            }
            if at < packet.len() {
                self.dropped += 1;
                eprintln!("[makepad-kvm] virtio-net: a {} byte frame did not fit the guest's {at} byte buffer; cut", frame.len());
            }
            self.mmio.queues[NET_QUEUE_RX as usize].push_used(mem, chain.head, at as u32)?;
            delivered = true;
        }
        if delivered {
            self.mmio.raise_used();
        }
        Ok(delivered)
    }

    /// Queues one frame for the guest. True when it (or older ones) went in: pulse the line.
    pub fn deliver(&mut self, frame: Vec<u8>, mem: &GuestRam) -> bool {
        if self.backlog.len() == NET_BACKLOG {
            self.backlog.pop_front();
            self.dropped += 1;
            if self.dropped.is_power_of_two() {
                eprintln!("[makepad-kvm] virtio-net: the guest is not receiving; {} frames dropped so far", self.dropped);
            }
        }
        self.backlog.push_back(frame);
        self.fill_rx(mem).unwrap_or_else(|e| {
            eprintln!("[makepad-kvm] virtio-net: the guest's receive queue is broken ({e:?})");
            false
        })
    }

    /// The frames the guest has queued for sending, each without its VirtIO header.
    fn take_tx(&mut self, mem: &GuestRam, sent: &mut Vec<Vec<u8>>) -> Result<bool, VirtioError> {
        let mut any = false;
        while let Some(chain) = self.mmio.queues[NET_QUEUE_TX as usize].pop_avail(mem)? {
            let mut packet = Vec::new();
            for buf in chain.bufs().iter().filter(|b| !b.device_writes) {
                let len = (buf.len as usize).min(NET_HDR_LEN + ETH_MAX_FRAME - packet.len());
                let start = packet.len();
                packet.resize(start + len, 0);
                mem.read(buf.addr, &mut packet[start..])?;
            }
            if packet.len() > NET_HDR_LEN {
                sent.push(packet.split_off(NET_HDR_LEN));
            }
            self.mmio.queues[NET_QUEUE_TX as usize].push_used(mem, chain.head, 0)?;
            any = true;
        }
        if any {
            self.mmio.raise_used();
        }
        Ok(any)
    }

    /// A register write. Frames the guest sent are appended to `sent`. True when the device
    /// has something for the guest: pulse its line.
    pub fn write(&mut self, offset: u64, len: usize, value: u64, mem: &GuestRam, sent: &mut Vec<Vec<u8>>) -> bool {
        let result = match self.mmio.write(offset, len, value) {
            MmioEffect::Notify(NET_QUEUE_TX) => self.take_tx(mem, sent),
            MmioEffect::Notify(_) => self.fill_rx(mem),
            MmioEffect::Reset => {
                self.backlog.clear();
                Ok(false)
            }
            MmioEffect::None => Ok(false),
        };
        result.unwrap_or_else(|e| {
            eprintln!("[makepad-kvm] virtio-net: the guest's queue is broken ({e:?})");
            false
        })
    }
}

/// Events for the guest that wait for an event buffer. Beyond this many the oldest goes: a
/// guest that takes no input for that long has lost its place in it anyway.
const INPUT_BACKLOG: usize = 4096;

/// The input device: every event it is given goes into the next buffer the guest's driver
/// has out on the event queue, in order, one event per buffer.
pub struct InputDevice {
    mmio: MmioDevice,
    backlog: VecDeque<VirtioInputEvent>,
    dropped: u64,
}

impl InputDevice {
    pub fn new() -> Self {
        Self { mmio: MmioDevice::new(VIRTIO_ID_INPUT, 0, &[], 2), backlog: VecDeque::new(), dropped: 0 }
    }

    pub fn read(&self, offset: u64, len: usize) -> u64 {
        self.mmio.read(offset, len)
    }

    /// Moves waiting events into the guest's event buffers while there are both.
    fn fill(&mut self, mem: &GuestRam) -> Result<bool, VirtioError> {
        let mut delivered = false;
        while let Some(&event) = self.backlog.front() {
            if !input_deliver(&mut self.mmio, mem, event)? {
                break;
            }
            self.backlog.pop_front();
            delivered = true;
        }
        Ok(delivered)
    }

    fn report(result: Result<bool, VirtioError>) -> bool {
        result.unwrap_or_else(|e| {
            eprintln!("[makepad-kvm] virtio-input: the guest's queue is broken ({e:?})");
            false
        })
    }

    /// Queues one event for the guest. True when it (or older ones) went in: pulse the line.
    pub fn deliver_event(&mut self, ev: VirtioInputEvent, mem: &GuestRam) -> bool {
        if self.backlog.len() == INPUT_BACKLOG {
            self.backlog.pop_front();
            self.dropped += 1;
            if self.dropped.is_power_of_two() {
                eprintln!("[makepad-kvm] virtio-input: the guest is not taking input; {} events dropped so far", self.dropped);
            }
        }
        self.backlog.push_back(ev);
        Self::report(self.fill(mem))
    }

    /// A register write. True when the device has something for the guest (events that
    /// waited for the buffers it just put out, or status buffers handed back): pulse its line.
    pub fn write(&mut self, offset: u64, len: usize, value: u64, mem: &GuestRam) -> bool {
        let result = match self.mmio.write(offset, len, value) {
            MmioEffect::Notify(INPUT_QUEUE_EVENT) => self.fill(mem),
            MmioEffect::Notify(_) => input_drain_status(&mut self.mmio, mem).map(|taken| taken != 0),
            MmioEffect::Reset => {
                self.backlog.clear();
                Ok(false)
            }
            MmioEffect::None => Ok(false),
        };
        Self::report(result)
    }
}
