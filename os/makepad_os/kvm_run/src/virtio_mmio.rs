//! The VirtIO-MMIO devices the monitor gives the guest: a block device on a disk image, a
//! network device on the bridge, and an input device that hands on the events it is given. The
//! register block and the virtqueue walking are the shared code in `makepad_os_core::virtio`,
//! the same the kernel's drivers are tested against.
//!
//! Every request is served on the vCPU thread that notified the queue, before the guest runs
//! again: the guest finds its answer in the used ring at once, and the interrupt confirms it.

use crate::disk::DiskFile;
use makepad_os_core::abi::{VirtioInputEvent, VIRTIO_ID_BLK, VIRTIO_ID_INPUT, VIRTIO_ID_NET};
use makepad_os_core::net_proto::ETH_MAX_FRAME;
use makepad_os_core::virtio::{
    blk_serve, input_deliver, input_drain_status, GuestMem, MmioDevice, MmioEffect, SectorBackend, VirtioError, INPUT_QUEUE_EVENT, NET_HDR_LEN, NET_QUEUE_RX, NET_QUEUE_TX, SECTOR_SIZE,
    VIRTIO_BLK_F_FLUSH, VIRTIO_NET_F_MAC,
};
use std::collections::VecDeque;

/// Guest RAM as the devices reach it: guest-physical address 0 is `ptr`.
#[derive(Clone, Copy)]
pub struct GuestRam {
    pub ptr: *mut u8,
    pub len: usize,
}

// Guest memory is shared with the running vCPUs by nature; devices touch only the buffers the
// guest handed them through a virtqueue.
unsafe impl Send for GuestRam {}
unsafe impl Sync for GuestRam {}

impl GuestMem for GuestRam {
    fn ptr(&self, gpa: u64, len: usize) -> Option<*mut u8> {
        let end = (gpa as usize).checked_add(len)?;
        (gpa <= usize::MAX as u64 && end <= self.len).then(|| unsafe { self.ptr.add(gpa as usize) })
    }
}

pub struct BlkDevice {
    mmio: MmioDevice,
    disk: DiskFile,
}

impl BlkDevice {
    pub fn new(disk: DiskFile) -> Self {
        let sectors = disk.len_bytes() / SECTOR_SIZE as u64;
        Self { mmio: MmioDevice::new(VIRTIO_ID_BLK, VIRTIO_BLK_F_FLUSH, &sectors.to_le_bytes(), 1), disk }
    }

    pub fn read(&self, offset: u64, len: usize) -> u64 {
        self.mmio.read(offset, len)
    }

    /// A register write. True when the device has something for the guest: pulse its line.
    pub fn write(&mut self, offset: u64, len: usize, value: u64, mem: &GuestRam) -> bool {
        if self.mmio.write(offset, len, value) != MmioEffect::Notify(0) {
            return false;
        }
        let mut served = false;
        loop {
            let step = self.mmio.queues[0].pop_avail(mem).and_then(|chain| match chain {
                Some(chain) => {
                    let written = blk_serve(&chain, mem, &mut self.disk)?;
                    self.mmio.queues[0].push_used(mem, chain.head, written)?;
                    Ok(true)
                }
                None => Ok(false),
            });
            match step {
                Ok(true) => served = true,
                Ok(false) => break,
                Err(e) => {
                    eprintln!("[makepad-kvm] virtio-blk: the guest's queue is broken ({e:?}); request not served");
                    break;
                }
            }
        }
        if served {
            self.mmio.raise_used();
        }
        served
    }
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
