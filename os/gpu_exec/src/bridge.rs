//! The pure part of moving a surface between two adapters: layout negotiation, the slot ring
//! both sides hand frames through, and the peer-to-peer topology gate.

use crate::topology::GpuKind;

/// One physically contiguous piece of a shared backing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DmaChunk {
    pub kva: u64,
    pub bus: u64,
    pub len: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SharedTextureHandle(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BridgePixelFormat {
    Bgra8Unorm,
    Rgba8Unorm,
    Rgba16Float,
    Rgb10A2Unorm,
}

impl BridgePixelFormat {
    /// Bytes per pixel.
    pub fn bpp(self) -> u32 {
        match self {
            Self::Rgba16Float => 8,
            Self::Bgra8Unorm | Self::Rgba8Unorm | Self::Rgb10A2Unorm => 4,
        }
    }

    pub fn bit(self) -> u32 {
        1 << self as u32
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SurfaceTiling {
    Linear,
    VendorTiled { vendor_id: u16, modifier: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BridgeTransport {
    /// Pinned host memory both adapters map.
    PathAHostRing,
    /// The producer writes the consumer's memory through its BAR.
    PathBP2pBar,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsumerAccess {
    DirectScanout,
    DirectSample,
    CopyToLocalVram,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsumerUse {
    DirectScanout,
    CompositorTexture,
}

/// What one adapter states about itself; nothing is inferred from its vendor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BridgeEndpointCaps {
    pub max_extent: [u32; 2],
    pub max_pitch_bytes: u32,
    pub linear_pitch_align: u32,
    pub page_align_bytes: u32,
    /// [`BridgePixelFormat::bit`] mask.
    pub supports_formats: u32,
    pub direct_linear_sysmem_scanout: bool,
    pub direct_linear_sysmem_sample: bool,
    pub prefers_wc_sysmem_scanout: bool,
    pub supports_p2p_bar_import: bool,
    pub supports_p2p_bar_export: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BridgeLayoutError {
    ZeroExtent,
    ExceedsMaxExtent,
    UnsupportedFormat,
    ZeroAlignment,
    PitchOverflow,
    PitchExceedsMax,
    SizeOverflow,
    /// The pitch or the allocation does not hold the image.
    PlaneOutOfBounds,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SharedSurfaceLayout {
    pub width: u32,
    pub height: u32,
    pub format: BridgePixelFormat,
    pub tiling: SurfaceTiling,
    pub plane_offset: u64,
    pub row_pitch: u32,
    pub total_bytes: u64,
    pub transport: BridgeTransport,
    pub consumer_mode: ConsumerAccess,
}

impl SharedSurfaceLayout {
    pub fn validate(&self) -> Result<(), BridgeLayoutError> {
        use BridgeLayoutError::*;
        if self.width == 0 || self.height == 0 { return Err(ZeroExtent) }
        if self.plane_offset >= self.total_bytes || self.row_pitch == 0 { return Err(PlaneOutOfBounds) }
        // A tiled pitch is the vendor's; only a linear image has a span to check.
        if self.tiling == SurfaceTiling::Linear {
            let row = u64::from(self.width) * u64::from(self.format.bpp());
            let end = u64::from(self.row_pitch)
                .checked_mul(u64::from(self.height - 1))
                .and_then(|size| size.checked_add(self.plane_offset))
                .and_then(|size| size.checked_add(row))
                .ok_or(SizeOverflow)?;
            if u64::from(self.row_pitch) < row || end > self.total_bytes { return Err(PlaneOutOfBounds) }
        }
        Ok(())
    }
}

fn lcm(a: u64, b: u64) -> Option<u64> {
    let (mut x, mut y) = (a, b);
    while y != 0 { (x, y) = (y, x % y) }
    a.checked_div(x)?.checked_mul(b)
}

/// The linear layout both adapters accept for one surface, and how it travels.
pub fn negotiate_bridge_layout(
    width: u32,
    height: u32,
    format: BridgePixelFormat,
    consumer_use: ConsumerUse,
    p2p_verified: bool,
    prod: &BridgeEndpointCaps,
    cons: &BridgeEndpointCaps,
) -> Result<SharedSurfaceLayout, BridgeLayoutError> {
    use BridgeLayoutError::*;
    if width == 0 || height == 0 { return Err(ZeroExtent) }
    if width > prod.max_extent[0].min(cons.max_extent[0])
        || height > prod.max_extent[1].min(cons.max_extent[1])
    {
        return Err(ExceedsMaxExtent)
    }
    if prod.supports_formats & cons.supports_formats & format.bit() == 0 { return Err(UnsupportedFormat) }
    if [prod.linear_pitch_align, cons.linear_pitch_align, prod.page_align_bytes, cons.page_align_bytes].contains(&0) {
        return Err(ZeroAlignment)
    }
    // The pitch is also a whole number of pixels and of 32-bit words.
    let pitch_align = lcm(prod.linear_pitch_align.into(), cons.linear_pitch_align.into())
        .and_then(|align| lcm(align, format.bpp().into()))
        .ok_or(PitchOverflow)?;
    let row_pitch = (u64::from(width) * u64::from(format.bpp()))
        .checked_next_multiple_of(pitch_align)
        .and_then(|pitch| u32::try_from(pitch).ok())
        .ok_or(PitchOverflow)?;
    if row_pitch > prod.max_pitch_bytes.min(cons.max_pitch_bytes) { return Err(PitchExceedsMax) }
    let page = lcm(prod.page_align_bytes.into(), cons.page_align_bytes.into()).ok_or(SizeOverflow)?;
    let total_bytes = u64::from(row_pitch)
        .checked_mul(height.into())
        .and_then(|size| size.checked_next_multiple_of(page))
        .ok_or(SizeOverflow)?;
    let transport = if p2p_verified && prod.supports_p2p_bar_export && cons.supports_p2p_bar_import {
        BridgeTransport::PathBP2pBar
    } else {
        BridgeTransport::PathAHostRing
    };
    let consumer_mode = match (transport, consumer_use) {
        (BridgeTransport::PathAHostRing, ConsumerUse::DirectScanout) if cons.direct_linear_sysmem_scanout => {
            ConsumerAccess::DirectScanout
        }
        (BridgeTransport::PathAHostRing, ConsumerUse::CompositorTexture) if cons.direct_linear_sysmem_sample => {
            ConsumerAccess::DirectSample
        }
        _ => ConsumerAccess::CopyToLocalVram,
    };
    let layout = SharedSurfaceLayout {
        width, height, format, tiling: SurfaceTiling::Linear, plane_offset: 0, row_pitch,
        total_bytes, transport, consumer_mode,
    };
    layout.validate()?;
    Ok(layout)
}

pub const FLIP_STALL_NS: u64 = 500_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DetachReason {
    ProducerLost,
    ProducerHung,
    ConsumerLost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BridgeSlotState {
    Free,
    ProducerBusy { write_seq: u64, submitted_ns: u64 },
    ReadyToConsume { write_seq: u64, completed_ns: u64 },
    ConsumerBusy { read_seq: u64, started_ns: u64 },
    Detached { reason: DetachReason },
}

/// What one poll changed; bit `i` of each mask is slot `i`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BridgePollEvents {
    /// Frames that became ready.
    pub completed: u8,
    /// Ready frames dropped for a newer one.
    pub superseded: u8,
    /// Slots the consumer is done with.
    pub released: u8,
    pub detached: u8,
}

/// The slots of one surface. The producer and the consumer each count their own timeline.
///
/// With three slots the producer never waits for a slower consumer. With two it waits while one
/// slot is on the consumer and the other holds the newest frame.
///
/// A detached slot is one the ring stops waiting for, not one the hardware is proven to have
/// left: stop a lost or hung adapter's bus mastering before freeing the backing.
#[derive(Debug)]
pub struct BridgeRing<const N: usize> {
    slots: [BridgeSlotState; N],
    write_seq: u64,
    read_seq: u64,
    hang_timeout_ns: u64,
    producer_gone: bool,
    consumer_gone: bool,
}

impl<const N: usize> Default for BridgeRing<N> {
    fn default() -> Self {
        Self::new(FLIP_STALL_NS)
    }
}

impl<const N: usize> BridgeRing<N> {
    const SLOTS_SUPPORTED: () = assert!(N == 2 || N == 3, "a bridge ring has two or three slots");

    /// `hang_timeout_ns` bounds a producer copy. The consumer may hold a slot on screen for
    /// any length of time, so its stalls are the display's to detect.
    pub fn new(hang_timeout_ns: u64) -> Self {
        let () = Self::SLOTS_SUPPORTED;
        Self {
            slots: [BridgeSlotState::Free; N], write_seq: 0, read_seq: 0, hang_timeout_ns,
            producer_gone: false, consumer_gone: false,
        }
    }

    pub fn slots(&self) -> &[BridgeSlotState; N] {
        &self.slots
    }

    /// A free slot and the producer timeline value its copy signals.
    pub fn try_acquire_write(&mut self, now_ns: u64) -> Option<(usize, u64)> {
        if self.producer_gone || self.consumer_gone { return None }
        let slot = self.slots.iter().position(|s| *s == BridgeSlotState::Free)?;
        self.write_seq += 1;
        self.slots[slot] = BridgeSlotState::ProducerBusy { write_seq: self.write_seq, submitted_ns: now_ns };
        Some((slot, self.write_seq))
    }

    /// The newest ready slot and the consumer timeline value its release signals. The last
    /// finished frame stays readable after the producer is lost.
    pub fn try_acquire_read(&mut self, now_ns: u64) -> Option<(usize, u64)> {
        if self.consumer_gone { return None }
        let slot = self.newest_ready()?;
        self.read_seq += 1;
        self.slots[slot] = BridgeSlotState::ConsumerBusy { read_seq: self.read_seq, started_ns: now_ns };
        Some((slot, self.read_seq))
    }

    fn newest_ready(&self) -> Option<usize> {
        self.slots.iter().enumerate()
            .filter_map(|(i, s)| match s {
                BridgeSlotState::ReadyToConsume { write_seq, .. } => Some((*write_seq, i)),
                _ => None,
            })
            .max()
            .map(|(_, i)| i)
    }

    /// Applies both timelines and any loss. Never waits.
    pub fn poll_slots(
        &mut self,
        prod_done_seq: u64,
        cons_done_seq: u64,
        prod_lost: bool,
        cons_lost: bool,
        now_ns: u64,
    ) -> BridgePollEvents {
        use BridgeSlotState::*;
        let mut events = BridgePollEvents::default();
        self.producer_gone |= prod_lost;
        self.consumer_gone |= cons_lost;
        for (i, slot) in self.slots.iter_mut().enumerate() {
            let bit = 1 << i;
            match *slot {
                ProducerBusy { write_seq, .. } if prod_done_seq >= write_seq => {
                    *slot = ReadyToConsume { write_seq, completed_ns: now_ns };
                    events.completed |= bit;
                }
                ProducerBusy { submitted_ns, .. } => {
                    // A lost consumer does not stop the producer's copy: the slot stays busy
                    // until that copy ends or the producer itself is given up on.
                    let reason = if prod_lost {
                        DetachReason::ProducerLost
                    } else if now_ns.saturating_sub(submitted_ns) >= self.hang_timeout_ns {
                        DetachReason::ProducerHung
                    } else {
                        continue;
                    };
                    self.producer_gone = true;
                    *slot = Detached { reason };
                    events.detached |= bit;
                }
                ConsumerBusy { read_seq, .. } if cons_done_seq >= read_seq => {
                    *slot = Free;
                    events.released |= bit;
                }
                ConsumerBusy { .. } if cons_lost => {
                    *slot = Detached { reason: DetachReason::ConsumerLost };
                    events.detached |= bit;
                }
                Free | ReadyToConsume { .. } | ConsumerBusy { .. } | Detached { .. } => {}
            }
        }
        // Only the newest finished frame is kept, and none for a lost consumer.
        let newest = self.newest_ready();
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if !matches!(slot, ReadyToConsume { .. }) { continue }
            if self.consumer_gone {
                *slot = Detached { reason: DetachReason::ConsumerLost };
                events.detached |= 1 << i;
            } else if Some(i) != newest {
                *slot = Free;
                events.superseded |= 1 << i;
            }
        }
        events
    }

    /// No copy or read is outstanding in the ring.
    pub fn can_reclaim_backing(&self) -> bool {
        !self.slots.iter().any(|s| {
            matches!(s, BridgeSlotState::ProducerBusy { .. } | BridgeSlotState::ConsumerBusy { .. })
        })
    }
}

pub const P2P_MIN_REBAR_BYTES: u64 = 256 << 20;

/// A bridge above an endpoint, with its access control bits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct P2pBridgeNode {
    pub index: u32,
    pub is_root_port: bool,
    pub acs_p2p_req_redirect: bool,
    pub acs_p2p_cpl_redirect: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct P2pEndpointInfo<'a> {
    pub kind: GpuKind,
    pub segment: u16,
    /// Size of the mapped VRAM BAR, 0 when unassigned.
    pub rebar_bytes: u64,
    /// The parent bridge first, the root port last.
    pub bridges: &'a [P2pBridgeNode],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum P2pRejectReason {
    DmaNotIdentity,
    SegmentMismatch,
    NotDiscrete,
    RebarTooSmall,
    AcsRedirect { bridge: u32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum P2pDecision {
    /// Both sit under one switch.
    EligibleSwitch,
    /// The path crosses the root complex, which may drop or slow peer traffic.
    EligibleRootComplexNeedsCanary,
    Rejected(P2pRejectReason),
}

/// The static gate for direct copies into the consumer's memory. `dma_usable` means bus
/// addresses are physical addresses (IOMMU off). Every eligible pair still needs a canary copy.
pub fn probe_p2p_topology(dma_usable: bool, prod: &P2pEndpointInfo, cons: &P2pEndpointInfo) -> P2pDecision {
    use P2pDecision::Rejected;
    use P2pRejectReason::*;
    if !dma_usable { return Rejected(DmaNotIdentity) }
    if prod.segment != cons.segment { return Rejected(SegmentMismatch) }
    if prod.kind != GpuKind::Discrete || cons.kind != GpuKind::Discrete { return Rejected(NotDiscrete) }
    if cons.rebar_bytes < P2P_MIN_REBAR_BYTES { return Rejected(RebarTooSmall) }
    let common = prod.bridges.iter().find(|a| cons.bridges.iter().any(|b| b.index == a.index));
    let switch = common.filter(|node| !node.is_root_port).map(|node| node.index);
    // Under a switch only the ports below the common one turn traffic; otherwise every one does.
    for path in [prod.bridges, cons.bridges] {
        let mut below = path.iter().take_while(|node| Some(node.index) != switch);
        if let Some(node) = below.find(|n| n.acs_p2p_req_redirect || n.acs_p2p_cpl_redirect) {
            return Rejected(AcsRedirect { bridge: node.index })
        }
    }
    if switch.is_some() {
        P2pDecision::EligibleSwitch
    } else {
        P2pDecision::EligibleRootComplexNeedsCanary
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use BridgeSlotState::*;

    fn caps(pitch_align: u32, page_align: u32) -> BridgeEndpointCaps {
        BridgeEndpointCaps {
            max_extent: [16384, 16384],
            max_pitch_bytes: 1 << 18,
            linear_pitch_align: pitch_align,
            page_align_bytes: page_align,
            supports_formats: BridgePixelFormat::Bgra8Unorm.bit() | BridgePixelFormat::Rgba16Float.bit(),
            direct_linear_sysmem_scanout: true,
            direct_linear_sysmem_sample: false,
            prefers_wc_sysmem_scanout: false,
            supports_p2p_bar_import: true,
            supports_p2p_bar_export: true,
        }
    }

    #[test]
    fn negotiate_layout_computes_lcm_pitch_and_rejects_mismatch() {
        use BridgeLayoutError::*;
        use BridgePixelFormat::*;
        let (prod, cons) = (caps(256, 4096), caps(192, 16384));
        let go = |w, h, format, use_, p2p, cons: &BridgeEndpointCaps| {
            negotiate_bridge_layout(w, h, format, use_, p2p, &prod, cons)
        };
        let layout = go(1000, 10, Bgra8Unorm, ConsumerUse::DirectScanout, false, &cons).unwrap();
        assert_eq!((layout.row_pitch, layout.total_bytes), (4608, 49152));
        assert_eq!(layout.consumer_mode, ConsumerAccess::DirectScanout);
        let texture = go(64, 64, Rgba16Float, ConsumerUse::CompositorTexture, false, &cons).unwrap();
        assert_eq!(texture.consumer_mode, ConsumerAccess::CopyToLocalVram);
        let peer = go(64, 64, Bgra8Unorm, ConsumerUse::DirectScanout, true, &cons).unwrap();
        assert_eq!((peer.transport, peer.consumer_mode),
            (BridgeTransport::PathBP2pBar, ConsumerAccess::CopyToLocalVram));

        let fail = |w, format, cons: &BridgeEndpointCaps| {
            go(w, 64, format, ConsumerUse::DirectScanout, false, cons).unwrap_err()
        };
        assert_eq!(fail(0, Bgra8Unorm, &cons), ZeroExtent);
        assert_eq!(fail(16385, Bgra8Unorm, &cons), ExceedsMaxExtent);
        assert_eq!(fail(64, Rgb10A2Unorm, &cons), UnsupportedFormat);
        assert_eq!(fail(64, Bgra8Unorm, &caps(0, 4096)), ZeroAlignment);
        assert_eq!(fail(64, Bgra8Unorm, &caps(u32::MAX, 4096)), PitchOverflow);
        let narrow = BridgeEndpointCaps { max_pitch_bytes: 128, ..cons };
        assert_eq!(fail(64, Bgra8Unorm, &narrow), PitchExceedsMax);
        // Two large coprime pages: rounding the image up to their multiple leaves 64 bits.
        let huge = BridgeEndpointCaps {
            max_extent: [u32::MAX; 2], max_pitch_bytes: u32::MAX, ..caps(4, 4_294_967_291)
        };
        let other = BridgeEndpointCaps { page_align_bytes: 4_294_967_279, ..huge };
        let size = negotiate_bridge_layout((1 << 30) - 1, u32::MAX, Bgra8Unorm, ConsumerUse::DirectScanout,
            false, &huge, &other);
        assert_eq!(size, Err(SizeOverflow));
        let short = SharedSurfaceLayout { total_bytes: 4096, ..layout };
        assert_eq!(short.validate(), Err(PlaneOutOfBounds));
    }

    #[test]
    fn double_and_triple_buffer_rings_supersede_stale_frames_without_blocking() {
        let mut ring = BridgeRing::<3>::default();
        assert_eq!(ring.try_acquire_write(0), Some((0, 1)));
        ring.poll_slots(1, 0, false, false, 1);
        assert_eq!(ring.try_acquire_read(2), Some((0, 1)));
        // The consumer keeps slot 0 on screen while the producer runs on.
        for seq in 2..50 {
            let (_, written) = ring.try_acquire_write(seq).unwrap();
            assert_eq!(written, seq);
            ring.poll_slots(seq, 0, false, false, seq);
        }
        assert!(!ring.can_reclaim_backing());
        let (slot, read) = ring.try_acquire_read(50).unwrap();
        assert!(matches!(ring.slots()[slot], ConsumerBusy { read_seq: 2, .. }));
        assert_eq!(read, 2);
        let events = ring.poll_slots(49, 1, false, false, 51);
        assert_eq!(events.released, 1);
        ring.poll_slots(49, 2, false, false, 52);
        assert!(ring.can_reclaim_backing());

        let mut ring = BridgeRing::<2>::default();
        ring.try_acquire_write(0).unwrap();
        ring.try_acquire_write(0).unwrap();
        assert_eq!(ring.try_acquire_write(0), None);
        let events = ring.poll_slots(2, 0, false, false, 1);
        assert_eq!((events.completed, events.superseded), (3, 1));
        assert_eq!(ring.try_acquire_read(2), Some((1, 1)));
        assert_eq!(ring.try_acquire_write(3), Some((0, 3)));
    }

    #[test]
    fn device_loss_detaches_without_stalling_the_other_side() {
        let mut ring = BridgeRing::<3>::default();
        ring.try_acquire_write(0).unwrap();
        ring.poll_slots(1, 0, false, false, 1);
        ring.try_acquire_write(2).unwrap();
        let events = ring.poll_slots(1, 0, true, false, 3);
        assert_eq!(events.detached, 2);
        assert_eq!(ring.slots()[1], Detached { reason: DetachReason::ProducerLost });
        assert_eq!(ring.try_acquire_write(4), None);
        assert_eq!(ring.try_acquire_read(4), Some((0, 1)), "the last good frame stays readable");

        let mut ring = BridgeRing::<2>::default();
        ring.try_acquire_write(10).unwrap();
        assert_eq!(ring.poll_slots(0, 0, false, false, 10 + FLIP_STALL_NS - 1).detached, 0);
        assert_eq!(ring.poll_slots(0, 0, false, false, 10 + FLIP_STALL_NS).detached, 1);
        assert_eq!(ring.slots()[0], Detached { reason: DetachReason::ProducerHung });
        assert_eq!(ring.try_acquire_write(FLIP_STALL_NS), None);

        let mut ring = BridgeRing::<3>::default();
        ring.try_acquire_write(0).unwrap();
        ring.poll_slots(1, 0, false, false, 1);
        ring.try_acquire_read(2).unwrap();
        ring.try_acquire_write(3).unwrap();
        // A consumer that holds a frame on screen is not hung.
        assert_eq!(ring.poll_slots(1, 0, false, false, 4).detached, 0);
        assert_eq!(ring.poll_slots(1, 0, false, true, 5).detached, 1);
        assert!(!ring.can_reclaim_backing(), "the producer is still copying");
        assert_eq!(ring.try_acquire_write(6), None);
        ring.poll_slots(2, 0, false, true, 7);
        assert_eq!(ring.slots()[1], Detached { reason: DetachReason::ConsumerLost });
        assert!(ring.can_reclaim_backing());
        assert_eq!(ring.try_acquire_read(8), None);
    }

    fn end(bridges: &[P2pBridgeNode]) -> P2pEndpointInfo<'_> {
        P2pEndpointInfo { kind: GpuKind::Discrete, segment: 0, rebar_bytes: 8 << 30, bridges }
    }

    #[test]
    fn p2p_topology_rejects_acs_redirect_and_missing_rebar() {
        use P2pDecision::*;
        use P2pRejectReason::*;
        let node = |index, is_root_port| P2pBridgeNode {
            index, is_root_port, acs_p2p_req_redirect: false, acs_p2p_cpl_redirect: false,
        };
        let (switch, root) = (node(2, false), node(1, true));
        let a = [node(3, false), switch, root];
        let b = [node(4, false), switch, root];
        let (prod, cons) = (end(&a), end(&b));
        assert_eq!(probe_p2p_topology(true, &prod, &cons), EligibleSwitch);
        assert_eq!(probe_p2p_topology(false, &prod, &cons), Rejected(DmaNotIdentity));
        assert_eq!(probe_p2p_topology(true, &prod, &P2pEndpointInfo { segment: 1, ..cons }), Rejected(SegmentMismatch));
        let igpu = P2pEndpointInfo { kind: GpuKind::Integrated, ..prod };
        assert_eq!(probe_p2p_topology(true, &igpu, &cons), Rejected(NotDiscrete));
        let small = P2pEndpointInfo { rebar_bytes: P2P_MIN_REBAR_BYTES - 1, ..cons };
        assert_eq!(probe_p2p_topology(true, &prod, &small), Rejected(RebarTooSmall));

        let redirected = [P2pBridgeNode { acs_p2p_cpl_redirect: true, ..node(4, false) }, switch, root];
        assert_eq!(probe_p2p_topology(true, &prod, &end(&redirected)), Rejected(AcsRedirect { bridge: 4 }));
        // Above the common switch the bits do not matter.
        let above = P2pBridgeNode { acs_p2p_req_redirect: true, ..root };
        let (a2, b2) = ([a[0], switch, above], [b[0], switch, above]);
        assert_eq!(probe_p2p_topology(true, &end(&a2), &end(&b2)), EligibleSwitch);

        let other = [node(5, true)];
        assert_eq!(probe_p2p_topology(true, &end(&[root]), &end(&other)), EligibleRootComplexNeedsCanary);
        assert_eq!(probe_p2p_topology(true, &end(&[above]), &end(&other)), Rejected(AcsRedirect { bridge: 1 }));
    }
}
