#![forbid(unsafe_code)]

use crate::bridge::{BridgePixelFormat, BridgeTransport, ConsumerUse};
use crate::gpu_bridge::{
    BridgeEndpoint, BridgeFrame, BridgeRequest, DmaQuarantine, LinearSurface, OsGpuBridge, PeerAperture,
};
use crate::hwenc_bridge::{
    self, DesklinkSurface, EncoderTransfer, HwEncSurface, SurfaceId, EAGAIN, EINVAL, ENODEV, EPERM,
};
use crate::topology::GpuId;
use std::sync::Arc;

const EIO: i32 = 5;

/// The pin holds the allocation and its GPU demand reference through unbind,
/// including late completions after the stream ends.
pub struct EncoderImage {
    pub handle: u64,
    pub linear: LinearSurface,
    pub bytes: u64,
    pub pin: Arc<dyn Send + Sync>,
}

pub struct EncoderImages {
    pub owner: u64,
    pub gpu: GpuId,
    pub slots: [EncoderImage; 3],
    pub endpoint: Box<dyn BridgeEndpoint>,
}

#[derive(Clone, Copy)]
enum TransferPhase {
    Idle,
    Producing,
    Copying(BridgeFrame, Option<u64>),
    Ready { target: usize, release: Option<u64> },
}

struct DesklinkBridge {
    surface: HwEncSurface,
    source: EncoderImages,
    target: EncoderImages,
    bridge: Option<OsGpuBridge<3>>,
    pending: [TransferPhase; 3],
    quarantine: DmaQuarantine,
    now: extern "C" fn() -> u64,
}

/// Bind a ring after the driver checks ownership. The descriptor's handle is a
/// logical surface ID. Only the trusted image pins supply GPU addresses. With a
/// peer reservation, the three target handles must name its three writable slots.
pub fn bind(
    pal: &'static crate::KernelPalTable, owner: u64, surface: HwEncSurface,
    mut source: EncoderImages, mut target: EncoderImages, mut peer: Option<PeerAperture<'_>>,
    quarantine: &mut DmaQuarantine,
) -> Result<[DesklinkSurface; 3], i32> {
    if owner == 0 || owner != source.owner || owner != target.owner { return Err(-EPERM) }
    let id = SurfaceId(u32::try_from(surface.handle).map_err(|_| -EINVAL)?);
    let (row, height) = surface.dma_rect()?;
    let (src, dst) = (source.gpu, target.gpu);
    if src == dst || source.slots.iter().any(|s| surface.stride_bytes != 0 && surface.stride_bytes != s.linear.pitch) {
        return Err(-EINVAL);
    }
    for images in [&source, &target] {
        for (i, image) in images.slots.iter().enumerate() {
            let size = u64::from(image.linear.pitch) * u64::from(height);
            let start = image.linear.va;
            let end = start.checked_add(size).ok_or(-EINVAL)?;
            if image.linear.pitch < row || size > image.bytes || images.slots[..i].iter().any(|prev| {
                let prev_end = prev.linear.va + u64::from(prev.linear.pitch) * u64::from(height);
                prev.handle == image.handle || (prev.linear.va < end && start < prev_end)
            }) { return Err(-EINVAL) }
        }
    }
    let request = BridgeRequest {
        width: row / 4, height, format: BridgePixelFormat::Bgra8Unorm,
        consumer_use: ConsumerUse::CompositorTexture,
    };
    let mut mapped = Err(-EAGAIN);
    source.endpoint.try_visit(&mut |producer| {
        target.endpoint.try_visit(&mut |consumer| {
            if producer.id() != src || consumer.id() != dst {
                mapped = Err(-EINVAL);
                return;
            }
            mapped = OsGpuBridge::<3>::new(pal, producer, consumer, request, peer.take(), quarantine)
                .map_err(|_| -EIO);
        });
    });
    let bridge = mapped?;
    if bridge.layout().transport == BridgeTransport::PathBP2pBar
        && target.slots.iter().enumerate().any(|(i, image)| image.linear != bridge.consumer_surface(i))
    {
        bridge.detach(quarantine);
        return Err(-EINVAL);
    }
    let handles = source.slots.each_ref().map(|s| s.handle);
    let mut bridge = Some(bridge);
    let result = hwenc_bridge::bind_ring(owner, src, id, handles, || {
        Some((dst, Box::new(DesklinkBridge {
            surface, source, target, bridge: bridge.take(), pending: [TransferPhase::Idle; 3],
            quarantine: DmaQuarantine::default(), now: pal.monotonic_ns,
        })))
    });
    // Another registration may have won while the worker was mapping.
    if let Some(unbound) = bridge { unbound.detach(quarantine) }
    result
}

impl EncoderTransfer for DesklinkBridge {
    /// Retry a busy slot with the same picture. Other slots can start their
    /// producer DMA while the encoder's local copy of this one is still pending.
    fn stage(&mut self, surface: HwEncSurface) -> Result<HwEncSurface, i32> {
        let key = DesklinkSurface::from_handle(surface.handle).ok_or(-EINVAL)?;
        let input = usize::from(key.slot);
        if key.gpu != self.source.gpu ||
            (HwEncSurface { handle: u64::from(key.id.0), bitrate_kbps: self.surface.bitrate_kbps, ..surface }) != self.surface {
            return Err(-EINVAL);
        }
        let bridge = self.bridge.as_mut().ok_or(-ENODEV)?;
        let now = (self.now)();
        let mut status = Ok(());
        self.source.endpoint.try_visit(&mut |gpu| {
            if matches!(self.pending[input], TransferPhase::Idle) {
                match bridge.try_submit(gpu, self.source.slots[input].linear, input as u64, now) {
                    Ok(true) => self.pending[input] = TransferPhase::Producing,
                    Ok(false) => {}
                    Err(_) => { status = Err(-EIO); return }
                }
            }
            while self.pending.iter().any(|p| matches!(p, TransferPhase::Producing)) {
                if bridge.poll_next(gpu, now).is_err() { status = Err(-EIO); return }
                let Some(frame) = bridge.try_acquire_read(now) else { break };
                let slot = frame.generation as usize;
                self.pending[slot] = if bridge.layout().transport == BridgeTransport::PathBP2pBar {
                    // The ring rotates its physical slots independently of the source.
                    let Some(target) = self.target.slots.iter().position(|s| s.linear == frame.surface) else {
                        status = Err(-EIO);
                        return;
                    };
                    TransferPhase::Ready { target, release: Some(frame.read_seq) }
                } else {
                    TransferPhase::Copying(frame, None)
                };
            }
        });
        status?;
        if self.pending.iter().any(|p| matches!(p, TransferPhase::Copying(..))) {
            self.target.endpoint.try_visit(&mut |gpu| {
                for (i, phase) in self.pending.iter_mut().enumerate() {
                    let TransferPhase::Copying(frame, fence) = phase else { continue };
                    if fence.is_none() {
                        match bridge.try_copy_to_local(gpu, *frame, self.target.slots[i].linear) {
                            Ok(seq) => *fence = seq,
                            Err(_) => { status = Err(-EIO); return }
                        }
                    }
                    if fence.is_some_and(|seq| bridge.poll_copy(gpu, seq)) {
                        bridge.release(frame.read_seq);
                        *phase = TransferPhase::Ready { target: i, release: None };
                    }
                }
            });
            status?;
        }
        let TransferPhase::Ready { target, .. } = self.pending[input] else { return Err(-EAGAIN) };
        let image = &self.target.slots[target];
        Ok(HwEncSurface { handle: image.handle, stride_bytes: image.linear.pitch, ..surface })
    }

    fn consumed(&mut self, surface: HwEncSurface) {
        let Some(key) = DesklinkSurface::from_handle(surface.handle) else { return };
        let phase = &mut self.pending[usize::from(key.slot)];
        if let TransferPhase::Ready { release, .. } = phase {
            if let (Some(bridge), Some(seq)) = (&mut self.bridge, release) { bridge.release(*seq) }
            *phase = TransferPhase::Idle;
        }
    }

    fn retire(&mut self) -> bool {
        if let Some(bridge) = &mut self.bridge {
            self.source.endpoint.try_visit(&mut |gpu| {
                let _ = bridge.poll(gpu, (self.now)());
            });
            for (slot, phase) in self.pending.iter().enumerate() {
                if !bridge.producer_done(slot as u64) { return false }
                if let TransferPhase::Copying(_, Some(seq)) = phase {
                    let mut done = false;
                    self.target.endpoint.try_visit(&mut |gpu| done = bridge.poll_copy(gpu, *seq));
                    if !done { return false }
                }
            }
            self.bridge.take().unwrap().detach(&mut self.quarantine);
        }
        self.source.endpoint.try_visit(&mut |gpu| self.quarantine.drain(gpu));
        self.target.endpoint.try_visit(&mut |gpu| self.quarantine.drain(gpu));
        self.quarantine.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::P2pEndpointInfo;
    use crate::gpu_bridge::tests::{test_peer_bridge, MockGpu};
    use crate::hwenc_bridge::FORMAT_NV12;
    use crate::topology::GpuKind;
    use std::sync::Mutex;

    extern "C" fn now() -> u64 { 1 }

    #[test]
    fn three_outstanding_images_keep_their_slot_across_peer_and_host_paths() {
        for direct in [true, false] {
            let endpoint = P2pEndpointInfo {
                kind: GpuKind::Discrete, segment: 0, rebar_bytes: 1 << 30, bridges: &[],
            };
            let mut producer = MockGpu { done: u64::from(direct), ..Default::default() };
            let mut consumer = MockGpu { id: 1, canary_matches: true, ..Default::default() };
            let bridge = test_peer_bridge(&mut producer, &mut consumer, BridgeRequest {
                width: 64, height: 12, format: BridgePixelFormat::Bgra8Unorm, consumer_use: ConsumerUse::CompositorTexture,
            }, PeerAperture {
                producer: endpoint, consumer: endpoint, dma_usable: direct, bar_bus: 1 << 32,
                offset: 0, consumer_va: 1 << 33, len: 3 * 4096, reservation: Arc::new(()),
            });
            assert_eq!(bridge.layout().transport == BridgeTransport::PathBP2pBar, direct);
            let producer = Arc::new(Mutex::new(producer));
            let consumer = Arc::new(Mutex::new(consumer));
            let images = |gpu, base: u64, endpoint: Arc<Mutex<MockGpu>>| EncoderImages {
                owner: 1, gpu: GpuId(gpu), endpoint: Box::new(endpoint),
                slots: [0, 1, 2].map(|i| EncoderImage {
                    handle: 100 + i, linear: LinearSurface { va: base + i * 4096, pitch: 256 },
                    bytes: 4096, pin: Arc::new(()),
                }),
            };
            let surface = HwEncSurface {
                handle: 42, width: 256, height: 8, stride_bytes: 256, format: FORMAT_NV12, bitrate_kbps: 0,
            };
            let picture = |slot| HwEncSurface {
                handle: DesklinkSurface { gpu: GpuId(0), id: SurfaceId(42), slot }.handle().unwrap(), ..surface
            };
            let mut transfer = DesklinkBridge {
                surface, source: images(0, 1 << 20, producer.clone()), target: images(1, 1 << 33, consumer.clone()),
                bridge: Some(bridge), pending: [TransferPhase::Idle; 3], quarantine: DmaQuarantine::default(), now,
            };
            for slot in [2, 0, 1] {
                assert_eq!(transfer.stage(picture(slot)), Err(-EAGAIN));
            }
            let submitted = producer.lock().unwrap().submitted;
            assert_eq!(submitted, 3 + u64::from(direct));
            producer.lock().unwrap().done = submitted;
            if !direct {
                assert_eq!(transfer.stage(picture(0)), Err(-EAGAIN));
                consumer.lock().unwrap().done = 3;
            }
            for (slot, mapped) in [(0, 1), (1, 2), (2, 0)] {
                let staged = transfer.stage(picture(slot)).unwrap();
                assert_eq!(staged.handle, 100 + if direct { mapped } else { u64::from(slot) });
                assert_eq!(staged.stride_bytes, 256);
                assert_eq!(transfer.stage(picture(slot)), Ok(staged));
                transfer.consumed(picture(slot));
            }
            assert_eq!(producer.lock().unwrap().submitted, submitted);
            assert_eq!(consumer.lock().unwrap().submitted, if direct { 0 } else { 3 });
            assert_eq!(transfer.stage(picture(1)), Err(-EAGAIN));
            assert!(!transfer.retire());
            producer.lock().unwrap().done += 1;
            assert!(transfer.retire());
            assert_eq!(producer.lock().unwrap().maps, 0);
            assert_eq!(consumer.lock().unwrap().maps, 0);
        }
    }
}
