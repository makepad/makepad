//! Generic class-driver host seam (`UsbHostClient`) and safe `SlotCap` (`UsbDeviceCap`) adapter.
//!
//! Keeps all USB class protocol logic strictly outside `xhci/`.

use super::trb::{Route, CC_BABBLE, CC_DATA_BUFFER};
use super::{Controller, Env, Fault, MS};
use crate::drv::{Clock, DmaAlloc, Mmio};
use crate::safe_hw::{IsochPacketMeta, IsochStatus, IsochStreamConfig, IsochStreamId, UsbDeviceCap, UsbError};
use crate::usb::{walk_config, ConfigItem, DeviceDesc, EndpointDesc, SetupPacket, SsEpCompanionDesc, UsbSpeed, DESC_SS_EP_COMPANION};
use crate::virtio::VirtioInputEvent;

/// Opaque client pipe identifier (`(slot << 8) | pipe_index`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PipeId(pub u16);

impl PipeId {
    pub const fn new(slot: u8, index: u8) -> Self {
        Self(((slot as u16) << 8) | index as u16)
    }

    pub const fn slot(self) -> u8 {
        (self.0 >> 8) as u8
    }

    pub const fn index(self) -> u8 {
        (self.0 & 0xFF) as u8
    }

    pub const fn as_isoch_stream_id(self) -> IsochStreamId {
        IsochStreamId(self.0)
    }

    pub const fn from_isoch_stream_id(id: IsochStreamId) -> Self {
        Self(id.0)
    }
}

/// Metadata delivered to [`UsbHostClient::on_device_attached`] after `SET_CONFIGURATION`.
#[derive(Clone, Copy, Debug)]
pub struct AttachedDevice<'a> {
    pub slot: u8,
    pub route: Route,
    pub speed: UsbSpeed,
    pub desc: DeviceDesc,
    pub config_desc: &'a [u8],
}

/// Completed Isochronous IN packet delivered to [`UsbHostClient::on_isoch_in`].
#[derive(Clone, Copy, Debug)]
pub struct IsochDone<'a> {
    pub slot: u8,
    pub pipe: PipeId,
    pub mfindex: u16,
    pub status: IsochStatus,
    pub data: &'a [u8],
}

/// Host-side class-driver dispatcher invoked by `Controller::pump_with`.
pub trait UsbHostClient {
    /// Called after `SET_CONFIGURATION` for every non-hub device.
    ///
    /// Return `true` when one or more class drivers claimed the device (suppressing xHCI's
    /// built-in boot-HID fallback), or `false` to allow the built-in boot-HID fallback.
    fn on_device_attached(&mut self, dev: AttachedDevice<'_>, cap: &mut dyn UsbDeviceCap) -> bool {
        let _ = (dev, cap);
        false
    }

    /// Called **before** `Disable Slot` and DMA release on hot-unplug or controller halt/stop.
    fn on_device_detached(&mut self, slot: u8) {
        let _ = slot;
    }

    /// Called during `pump_with` when an Isochronous IN packet completes.
    ///
    /// Return `true` if consumed (xHCI immediately replenishes the DMA slot), or `false` to
    /// buffer the packet for polling via [`UsbDeviceCap::isoch_poll_in`].
    fn on_isoch_in(&mut self, done: IsochDone<'_>) -> bool {
        let _ = done;
        false
    }

    /// Called during `pump_with` when an Isochronous OUT slot completes or needs priming.
    ///
    /// Return `Some(len)` (bytes written into `dst`) to immediately queue the next Isoch OUT
    /// packet, or `None` if packets are submitted manually via [`UsbDeviceCap::isoch_submit_out`].
    fn on_isoch_out_refill(&mut self, slot: u8, pipe: PipeId, dst: &mut [u8]) -> Option<usize> {
        let _ = (slot, pipe, dst);
        None
    }
}

/// Default no-op host client used by `Controller::pump`, preserving 100% legacy boot-HID behavior.
pub struct NoopClient;

impl UsbHostClient for NoopClient {}

pub(crate) fn fault_to_usb_error(f: Fault) -> UsbError {
    match f {
        Fault::Stall => UsbError::Stall,
        Fault::Timeout => UsbError::Timeout,
        Fault::Stopped | Fault::Disconnected => UsbError::Disconnected,
        Fault::InvalidArg | Fault::Descriptor => UsbError::InvalidArg,
        Fault::Code(CC_BABBLE) | Fault::Code(CC_DATA_BUFFER) => UsbError::Overflow,
        Fault::Code(_) | Fault::Memory | Fault::Port | Fault::Depth => UsbError::Io,
    }
}

/// Safe [`UsbDeviceCap`] adapter scoped strictly to a single xHCI `slot`.
pub struct SlotCap<'a, M: Mmio, A: DmaAlloc, C: Clock> {
    ctl: &'a mut Controller<M, A>,
    slot: u8,
    desc: DeviceDesc,
    speed: UsbSpeed,
    config_desc: &'a [u8],
    dma: &'a mut A,
    clock: &'a C,
    input: &'a mut dyn FnMut(VirtioInputEvent),
}

impl<'a, M: Mmio, A: DmaAlloc, C: Clock> SlotCap<'a, M, A, C> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        ctl: &'a mut Controller<M, A>,
        slot: u8,
        desc: DeviceDesc,
        speed: UsbSpeed,
        config_desc: &'a [u8],
        dma: &'a mut A,
        clock: &'a C,
        input: &'a mut dyn FnMut(VirtioInputEvent),
    ) -> Self {
        Self { ctl, slot, desc, speed, config_desc, dma, clock, input }
    }

    pub const fn slot(&self) -> u8 {
        self.slot
    }

    fn timeout_ns(timeout_ms: u32) -> u64 {
        u64::from(timeout_ms.max(1)).saturating_mul(MS)
    }
}

const MAX_ALT_ENDPOINTS: usize = 16;

/// Walks `config_desc` to extract endpoints for `(interface, alt)` along with any trailing SS
/// endpoint companion descriptor. Returns `None` if `(interface, alt)` is not found in a non-empty
/// configuration descriptor.
fn collect_alt_endpoints(
    config_desc: &[u8],
    interface: u8,
    alt: u8,
    out: &mut [(EndpointDesc, Option<SsEpCompanionDesc>); MAX_ALT_ENDPOINTS],
) -> Option<usize> {
    if config_desc.is_empty() {
        return Some(0);
    }
    let mut found_if = false;
    let mut active = false;
    let mut count = 0usize;
    walk_config(config_desc, |item| match item {
        ConfigItem::Interface(i) => {
            active = i.number == interface && i.alt == alt;
            if active {
                found_if = true;
            }
        }
        ConfigItem::Endpoint(ep) if active => {
            if count < MAX_ALT_ENDPOINTS {
                out[count] = (ep, None);
                count += 1;
            }
        }
        ConfigItem::Other { kind: DESC_SS_EP_COMPANION, body } if active && count > 0 => {
            if out[count - 1].1.is_none() {
                out[count - 1].1 = crate::usb::parse_ss_ep_companion(body);
            }
        }
        _ => {}
    });
    found_if.then_some(count)
}

/// Finds which interface number owns `ep_addr` in `config_desc` (preferring Alt 0). Defaults to 0.
fn find_ep_interface(config_desc: &[u8], ep_addr: u8) -> u8 {
    let mut cur_if = 0u8;
    let mut cur_alt = 0u8;
    let mut fallback: Option<u8> = None;
    let mut alt0: Option<u8> = None;
    walk_config(config_desc, |item| match item {
        ConfigItem::Interface(i) => {
            cur_if = i.number;
            cur_alt = i.alt;
        }
        ConfigItem::Endpoint(ep) if ep.address == ep_addr => {
            if cur_alt == 0 && alt0.is_none() {
                alt0 = Some(cur_if);
            }
            if fallback.is_none() {
                fallback = Some(cur_if);
            }
        }
        _ => {}
    });
    alt0.or(fallback).unwrap_or(0)
}

impl<M: Mmio, A: DmaAlloc, C: Clock> UsbDeviceCap for SlotCap<'_, M, A, C> {
    fn device_desc(&self) -> DeviceDesc {
        self.desc
    }

    fn speed(&self) -> UsbSpeed {
        self.speed
    }

    fn config_desc(&self) -> &[u8] {
        self.config_desc
    }

    fn control_transfer(&mut self, setup: SetupPacket, data: &mut [u8], timeout_ms: u32) -> Result<usize, UsbError> {
        let mut noop = NoopClient;
        let mut forward = |e| (self.input)(e);
        let mut env = Env { dma: self.dma, clock: self.clock, input: &mut forward, host: &mut noop };
        self.ctl
            .control_xfer(&mut env, self.slot, setup, data, Self::timeout_ns(timeout_ms))
            .map_err(fault_to_usb_error)
    }

    fn bulk_in(&mut self, ep: u8, buf: &mut [u8], timeout_ms: u32) -> Result<usize, UsbError> {
        if ep & 0x80 == 0 {
            return Err(UsbError::InvalidArg);
        }
        let mut noop = NoopClient;
        let mut forward = |e| (self.input)(e);
        let mut env = Env { dma: self.dma, clock: self.clock, input: &mut forward, host: &mut noop };
        self.ctl
            .bulk_in_xfer(&mut env, self.slot, ep, buf, Self::timeout_ns(timeout_ms))
            .map_err(fault_to_usb_error)
    }

    fn bulk_out(&mut self, ep: u8, data: &[u8], timeout_ms: u32) -> Result<usize, UsbError> {
        if ep & 0x80 != 0 {
            return Err(UsbError::InvalidArg);
        }
        let mut noop = NoopClient;
        let mut forward = |e| (self.input)(e);
        let mut env = Env { dma: self.dma, clock: self.clock, input: &mut forward, host: &mut noop };
        self.ctl
            .bulk_out_xfer(&mut env, self.slot, ep, data, Self::timeout_ns(timeout_ms))
            .map_err(fault_to_usb_error)
    }

    fn interrupt_in(&mut self, ep: u8, buf: &mut [u8], timeout_ms: u32) -> Result<usize, UsbError> {
        if ep & 0x80 == 0 {
            return Err(UsbError::InvalidArg);
        }
        let mut noop = NoopClient;
        let mut forward = |e| (self.input)(e);
        let mut env = Env { dma: self.dma, clock: self.clock, input: &mut forward, host: &mut noop };
        self.ctl
            .interrupt_in_xfer(&mut env, self.slot, ep, buf, Self::timeout_ns(timeout_ms))
            .map_err(fault_to_usb_error)
    }

    fn poll_interrupt_in(&mut self, ep: u8, buf: &mut [u8]) -> Result<Option<usize>, UsbError> {
        self.ctl.poll_interrupt_in(self.slot, ep, buf).map_err(fault_to_usb_error)
    }

    fn poll_out(&mut self, ep: u8, data: &[u8]) -> Result<Option<usize>, UsbError> {
        self.ctl.poll_out(self.slot, ep, data).map_err(fault_to_usb_error)
    }

    fn drop_endpoints(&mut self) -> Result<(), UsbError> {
        let mut noop = NoopClient;
        let mut forward = |e| (self.input)(e);
        let mut env = Env { dma: self.dma, clock: self.clock, input: &mut forward, host: &mut noop };
        self.ctl.drop_endpoints(&mut env, self.slot).map_err(fault_to_usb_error)
    }

    fn interrupt_out(&mut self, ep: u8, data: &[u8], timeout_ms: u32) -> Result<usize, UsbError> {
        if ep & 0x80 != 0 {
            return Err(UsbError::InvalidArg);
        }
        let mut noop = NoopClient;
        let mut forward = |e| (self.input)(e);
        let mut env = Env { dma: self.dma, clock: self.clock, input: &mut forward, host: &mut noop };
        self.ctl
            .interrupt_out_xfer(&mut env, self.slot, ep, data, Self::timeout_ns(timeout_ms))
            .map_err(fault_to_usb_error)
    }

    fn reset_endpoint(&mut self, ep: u8) -> Result<(), UsbError> {
        let mut noop = NoopClient;
        let mut forward = |e| (self.input)(e);
        let mut env = Env { dma: self.dma, clock: self.clock, input: &mut forward, host: &mut noop };
        self.ctl
            .reset_client_pipe(&mut env, self.slot, ep)
            .map_err(fault_to_usb_error)
    }

    fn set_interface(&mut self, interface: u8, alt: u8) -> Result<(), UsbError> {
        let empty = (EndpointDesc { address: 0, attributes: 0, max_packet: 0, interval: 0 }, None);
        let mut eps = [empty; MAX_ALT_ENDPOINTS];
        let count = collect_alt_endpoints(self.config_desc, interface, alt, &mut eps).ok_or(UsbError::InvalidArg)?;
        let mut noop = NoopClient;
        let mut forward = |e| (self.input)(e);
        let mut env = Env { dma: self.dma, clock: self.clock, input: &mut forward, host: &mut noop };
        self.ctl
            .set_interface_and_reconfigure(&mut env, self.slot, interface, alt, &eps[..count])
            .map_err(fault_to_usb_error)
    }

    fn configure_endpoints(&mut self, eps: &[(EndpointDesc, Option<SsEpCompanionDesc>)]) -> Result<(), UsbError> {
        if eps.len() > MAX_ALT_ENDPOINTS {
            return Err(UsbError::InvalidArg);
        }
        let empty = (0u8, EndpointDesc { address: 0, attributes: 0, max_packet: 0, interval: 0 }, None);
        let mut with_if = [empty; MAX_ALT_ENDPOINTS];
        for (i, &(ep, ss)) in eps.iter().enumerate() {
            let iface = find_ep_interface(self.config_desc, ep.address);
            with_if[i] = (iface, ep, ss);
        }
        let mut noop = NoopClient;
        let mut forward = |e| (self.input)(e);
        let mut env = Env { dma: self.dma, clock: self.clock, input: &mut forward, host: &mut noop };
        self.ctl
            .configure_client_endpoints(&mut env, self.slot, &with_if[..eps.len()])
            .map_err(fault_to_usb_error)
    }

    fn open_isoch_stream(&mut self, ep: u8, cfg: IsochStreamConfig) -> Result<IsochStreamId, UsbError> {
        let iface = find_ep_interface(self.config_desc, ep);
        let mut noop = NoopClient;
        let mut forward = |e| (self.input)(e);
        let mut env = Env { dma: self.dma, clock: self.clock, input: &mut forward, host: &mut noop };
        self.ctl
            .open_isoch_stream(&mut env, self.slot, iface, ep, cfg)
            .map_err(fault_to_usb_error)
    }

    fn close_isoch_stream(&mut self, stream: IsochStreamId) -> Result<(), UsbError> {
        let mut noop = NoopClient;
        let mut forward = |e| (self.input)(e);
        let mut env = Env { dma: self.dma, clock: self.clock, input: &mut forward, host: &mut noop };
        self.ctl
            .close_isoch_stream(&mut env, self.slot, stream)
            .map_err(fault_to_usb_error)
    }

    fn isoch_poll_in(&mut self, stream: IsochStreamId, dst: &mut [u8]) -> Result<IsochPacketMeta, UsbError> {
        let mut noop = NoopClient;
        let mut forward = |e| (self.input)(e);
        let mut env = Env { dma: self.dma, clock: self.clock, input: &mut forward, host: &mut noop };
        self.ctl
            .isoch_poll_in(&mut env, self.slot, stream, dst)
            .map_err(fault_to_usb_error)
    }

    fn isoch_submit_out(&mut self, stream: IsochStreamId, src: &[u8], frame_id: Option<u16>) -> Result<(), UsbError> {
        let mut noop = NoopClient;
        let mut forward = |e| (self.input)(e);
        let mut env = Env { dma: self.dma, clock: self.clock, input: &mut forward, host: &mut noop };
        self.ctl
            .isoch_submit_out(&mut env, self.slot, stream, src, frame_id)
            .map_err(fault_to_usb_error)
    }

    fn mfindex(&self) -> u16 {
        self.ctl.mfindex()
    }

    fn is_connected(&self) -> bool {
        self.ctl.running && self.ctl.is_slot_connected(self.slot)
    }
}
