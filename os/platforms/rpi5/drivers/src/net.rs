//! Moves frames between the GEM and the kernel's queues, for one thread that owns both ends.
//! The thread sleeps between calls; interrupts only wake it.

use makepad_os_core::drv::{Clock, DmaMem, Mmio};
use makepad_os_core::hal::HalError;
use makepad_os_core::net_proto::{NetDevice, ETH_MAX_FRAME};
use crate::gem_eth::{Gem, NonCached, PayloadCache, RING_LEN};

/// How often the PHY is asked for the link. It has no interrupt line here.
const LINK_NS: u64 = 500_000_000;
/// ISR.HRESP: the DMA engine got a bus error.
const BUS_ERROR: u32 = 1 << 11;

/// The kernel's raw Ethernet queues.
pub trait Frames {
    /// Takes the next frame to send, if there is one.
    fn transmit(&mut self, out: &mut [u8]) -> Option<usize>;
    fn receive(&mut self, frame: &[u8]);
    /// The link came up at, changed to, or went down to (0) this many Mbit/s.
    fn link(&mut self, mbps: u32);
}

pub struct NetService<M, B, C = NonCached> {
    gem: Gem<M, B, C>,
    buf: [u8; ETH_MAX_FRAME],
    /// The frame that found the ring full, and its length.
    held: Option<([u8; ETH_MAX_FRAME], usize)>,
    mbps: u32,
    link_due: u64,
    bus_errors: u64,
}

impl<M: Mmio, B: DmaMem, C: PayloadCache<B>> NetService<M, B, C> {
    pub fn new(gem: Gem<M, B, C>, clock: &impl Clock) -> Self {
        Self { gem, buf: [0; ETH_MAX_FRAME], held: None, mbps: 0, link_due: clock.now_ns(), bus_errors: 0 }
    }

    /// DMA errors since the start: the inbound window or a ring address is wrong.
    pub fn bus_errors(&self) -> u64 { self.bus_errors }

    /// One bounded pass over both rings. True: more is waiting, call again. False: the MAC's
    /// events are cleared. Re-arm its vector (`Rp1Msix::acknowledge`) and sleep.
    pub fn poll(&mut self, clock: &impl Clock, frames: &mut impl Frames) -> Result<bool, HalError> {
        if clock.now_ns() >= self.link_due {
            self.link_due = clock.now_ns().saturating_add(LINK_NS);
            self.poll_link(clock, frames)?;
        }
        let mut received = 0;
        while received < RING_LEN {
            let Some(len) = self.gem.recv(&mut self.buf) else { break };
            frames.receive(&self.buf[..len]);
            received += 1;
        }
        let sent = self.send(frames);
        let (events, _, _) = self.gem.acknowledge();
        self.bus_errors += u64::from(events & BUS_ERROR != 0);
        // A frame that arrived before the acknowledgement raises nothing any more.
        Ok(received == RING_LEN || sent == RING_LEN || self.gem.rx_ready())
    }

    fn poll_link(&mut self, clock: &impl Clock, frames: &mut impl Frames) -> Result<(), HalError> {
        let link = self.gem.poll_link(clock);
        let mbps = link.map_or(0, |link| if link.up { link.speed_mbps.into() } else { 0 });
        if mbps != self.mbps {
            self.mbps = mbps;
            frames.link(mbps);
        }
        link.map(|_| ())
    }

    fn send(&mut self, frames: &mut impl Frames) -> usize {
        for sent in 0..RING_LEN {
            if let Some((frame, len)) = &self.held {
                if self.mbps != 0 && !self.gem.send(&frame[..*len]) { return 0; }
                self.held = None;
            }
            let Some(len) = frames.transmit(&mut self.buf) else { return sent };
            // Without a link frames are dropped, not sent stale once it is back.
            if self.mbps != 0 && !self.gem.send(&self.buf[..len]) {
                self.held = Some((self.buf, len));
                return 0;
            }
        }
        RING_LEN
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gem_eth::{reg::*, tests::Mock, Config};
    use crate::mock::{Buffer, Pool, Timer};
    use std::{collections::VecDeque, vec, vec::Vec};

    #[derive(Default)]
    struct Queues {
        tx: VecDeque<Vec<u8>>,
        rx: Vec<Vec<u8>>,
        links: Vec<u32>,
    }

    impl Frames for Queues {
        fn transmit(&mut self, out: &mut [u8]) -> Option<usize> {
            let frame = self.tx.pop_front()?;
            out[..frame.len()].copy_from_slice(&frame);
            Some(frame.len())
        }
        fn receive(&mut self, frame: &[u8]) { self.rx.push(frame.to_vec()); }
        fn link(&mut self, mbps: u32) { self.links.push(mbps); }
    }

    /// The rings and the payload pool, as the MAC sees them.
    struct Memory { rings: Buffer, pool: Buffer }

    impl Memory {
        fn rx(&self, slot: usize, byte: u8) {
            self.pool.write(slot * 2048, &[byte; 64]);
            self.rings.w32(slot * 16 + 4, 3 << 14 | 64);
            self.rings.w32(slot * 16, self.rings.r32(slot * 16) | 1);
        }
        fn tx_done(&self, slot: usize) {
            let at = (RING_LEN + slot) * 16 + 4;
            self.rings.w32(at, self.rings.r32(at) | 1 << 31);
        }
        fn tx_byte(&self, slot: usize) -> u8 { self.pool.r32((RING_LEN + slot) * 2048) as u8 }
    }

    fn start<'a>(mac: &'a Mock, clock: &Timer) -> (NetService<&'a Mock, Buffer>, Memory) {
        let mut pool = Pool::new(0);
        let gem = Gem::start(mac, &mut pool, clock, Config::detect([2, 0, 0, 0, 0, 1], mac), NonCached).ok().unwrap();
        let memory = Memory { rings: pool.buffers[0].clone(), pool: pool.buffers[1].clone() };
        (NetService::new(gem, clock), memory)
    }

    #[test]
    fn frames_cross_in_both_directions_and_events_are_cleared() {
        let (mac, clock, mut q) = (Mock::new(1), Timer::default(), Queues::default());
        let (mut net, mem) = start(&mac, &clock);
        q.tx.push_back(vec![0xaa; 60]);
        mem.rx(0, 1);
        mem.rx(1, 2);
        mac.regs.set(ISR, 1 << 1 | BUS_ERROR);
        mac.regs.set(RSR, 2);
        assert_eq!(net.poll(&clock, &mut q), Ok(false));
        assert_eq!(q.links, [1000]);
        assert_eq!(q.rx, [vec![1; 64], vec![2; 64]]);
        assert_eq!(mem.tx_byte(0), 0xaa);
        assert_eq!((mac.r32(ISR), mac.r32(RSR), net.bus_errors()), (0, 0, 1));
        assert_eq!(net.poll(&clock, &mut q), Ok(false));
        assert_eq!((q.rx.len(), q.links.len()), (2, 1));
    }

    #[test]
    fn a_full_ring_holds_one_frame_and_keeps_the_order() {
        let (mac, clock, mut q) = (Mock::new(1), Timer::default(), Queues::default());
        let (mut net, mem) = start(&mac, &clock);
        q.tx.extend((0..RING_LEN as u8 + 2).map(|n| vec![n; 60]));
        assert_eq!(net.poll(&clock, &mut q), Ok(true), "a whole ring was sent, more may wait");
        assert_eq!(net.poll(&clock, &mut q), Ok(false), "the completion interrupt continues");
        assert_eq!(q.tx.len(), 1);
        mem.tx_done(0);
        assert_eq!(net.poll(&clock, &mut q), Ok(false));
        assert_eq!((mem.tx_byte(0), mem.tx_byte(1), q.tx.len()), (RING_LEN as u8, 1, 0));
        mem.tx_done(1);
        assert_eq!(net.poll(&clock, &mut q), Ok(false));
        assert_eq!(mem.tx_byte(1), RING_LEN as u8 + 1);
    }

    #[test]
    fn a_busy_receiver_returns_after_one_ring() {
        let (mac, clock, mut q) = (Mock::new(1), Timer::default(), Queues::default());
        let (mut net, mem) = start(&mac, &clock);
        for slot in 0..RING_LEN { mem.rx(slot, slot as u8); }
        assert_eq!(net.poll(&clock, &mut q), Ok(true));
        assert_eq!(q.rx.len(), RING_LEN);
        mem.rx(0, 9);
        assert_eq!(net.poll(&clock, &mut q), Ok(false));
        assert_eq!(q.rx.last(), Some(&vec![9; 64]));
    }

    #[test]
    fn link_changes_are_reported_once_and_drop_waiting_frames() {
        let (mac, clock, mut q) = (Mock::new(1), Timer::default(), Queues::default());
        let (mut net, mem) = start(&mac, &clock);
        mac.phy[1].set(0);
        q.tx.push_back(vec![1; 60]);
        assert_eq!(net.poll(&clock, &mut q), Ok(false));
        assert!(q.links.is_empty() && q.tx.is_empty());
        mac.phy[1].set(0x24);
        mac.phy[0x19].set(0x504);
        assert_eq!(net.poll(&clock, &mut q), Ok(false));
        assert!(q.links.is_empty(), "not due yet");
        clock.wait(LINK_NS);
        q.tx.push_back(vec![2; 60]);
        assert_eq!(net.poll(&clock, &mut q), Ok(false));
        assert_eq!((&q.links[..], mem.tx_byte(0)), (&[100][..], 2));
        // An unplugged MDIO bus reads all ones.
        mac.phy[1].set(u16::MAX);
        clock.wait(LINK_NS);
        assert_eq!(net.poll(&clock, &mut q), Err(HalError::Io));
        assert_eq!(q.links, [100, 0]);
    }
}
