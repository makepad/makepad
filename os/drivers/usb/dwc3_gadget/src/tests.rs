mod sim;

use crate::cdc_acm::{ByteQueue, LineCoding};
use crate::cdc_ecm::{FrameQueue, MacPair, PacketFilter, MAX_FRAME, QUEUE_FRAMES};
use crate::dwc3::*;
use crate::usb_desc::{Pipe, CONFIG_BYTES};
use crate::{Error, Identity, News, PortStatus, PortWatch, Queues, UsbGadget};
use makepad_os_core::safe_hw::UsbError;
use makepad_os_core::usb::{summarize_config, walk_config, ConfigItem, SetupPacket};
use sim::*;
use std::boxed::Box;
use std::vec;
use std::vec::Vec;
use usb_cdc_net::{usb_cdc_net_probe, Notification};

const HIGH: u32 = 0;
const FULL: u32 = 1;

fn frame(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)).collect()
}
fn build(core: &Shared) -> Result<Gadget, Error> {
    let queues = Box::leak(Box::new(Queues::new()));
    UsbGadget::new(core.clone(), Memory(core.clone()), Time::default(), Identity::development(UNIT), queues)
}
fn received(host: &mut Host) -> Option<Vec<u8>> {
    let mut frame = None;
    host.gadget.receive_frame(|f| {
        frame = Some(f.to_vec());
        true
    });
    frame
}

#[test]
fn bring_up_programs_a_usb2_device() {
    let core = Shared::new();
    let mut gadget = build(&core).unwrap();
    assert_eq!(core.reg(GCTL), GCTL_ROLE_DEVICE);
    assert_eq!(core.reg(GUSB2PHYCFG), PHY_UTMI_16 | PHY_TURNAROUND_16);
    assert_eq!((core.reg(DCFG), core.reg(DCTL)), (0, 0), "high speed, no LPM, no U1 or U2, off the bus");
    gadget.connect().unwrap();
    assert_eq!(core.reg(DCTL), DCTL_RUN);
    assert_eq!((core.reg(DEVTEN), core.reg(DALEPENA)), (DEVTEN_USED, 3));
    assert_eq!(core.reg(GEVNTSIZ), 4096);
    gadget.disconnect().unwrap();
    assert_eq!((core.reg(DCTL) & DCTL_RUN, core.reg(DEVTEN), core.reg(DALEPENA)), (0, 0, 0));
    assert!(gadget.into_dma().is_ok());
}

#[test]
fn bring_up_refuses_what_it_cannot_drive() {
    let with = |change: fn(&mut Core)| {
        let core = Shared::new();
        change(&mut core.0.borrow_mut());
        build(&core).err()
    };
    let other = |c: &mut Core| { c.regs.insert(GSNPSID, 0x3331_300a); };
    assert_eq!(with(other), Some(Error::NotDwc3(0x3331_300a)));
    // Five IN endpoints are the fewest: 9 is the highest physical one.
    assert_eq!(with(|c| { c.regs.insert(GHWPARAMS3, 16 << 12 | 4 << 18); }), Some(Error::TooFewEndpoints));
    assert_eq!(with(|c| { c.regs.insert(GHWPARAMS3, 9 << 12 | 5 << 18); }), Some(Error::TooFewEndpoints));
    assert_eq!(with(|c| { c.regs.insert(GHWPARAMS3, 10 << 12 | 5 << 18); }), None);
    assert_eq!(with(|c| c.memory.truncate(DMA_BYTES - 1)), Some(Error::Memory));
    assert_eq!(with(|c| c.reset_sticks = true), Some(Error::ResetTimeout));
}

#[test]
fn memory_in_use_is_never_freed() {
    // A halt that is confirmed gives it back, at a drop as well.
    let host = Host::attach(HIGH);
    let core = host.core.clone();
    drop(host);
    assert_eq!((core.0.borrow().freed, core.reg(DCTL) & DCTL_RUN), (1, 0));

    // One that is not keeps it for good.
    let host = Host::attach(HIGH);
    let core = host.core.clone();
    core.0.borrow_mut().halt_sticks = true;
    let Err(gadget) = host.gadget.into_dma() else { panic!("the controller runs") };
    assert_eq!(core.0.borrow().freed, 0);
    drop(gadget);
    assert_eq!(core.0.borrow().freed, 0);

    // The same when the core cannot even be reset.
    let core = Shared::new();
    core.0.borrow_mut().reset_sticks = true;
    core.0.borrow_mut().halt_sticks = true;
    assert_eq!(build(&core).err(), Some(Error::ResetTimeout));
    assert_eq!(core.0.borrow().freed, 0);

    // A start that fails leaves the bus again.
    let core = Shared::new();
    let mut gadget = build(&core).unwrap();
    core.0.borrow_mut().fault = Some(Fault::fail(Command::StartTransfer));
    assert!(matches!(gadget.connect(), Err(Error::CommandFailed { .. })));
    assert!(gadget.into_dma().is_ok());
    assert_eq!(core.0.borrow().freed, 1);
}

#[test]
fn delays_last_on_a_clock_that_wakes_early_and_end_on_one_that_stands_still() {
    let time = Time::default();
    let build = |time: &Time| {
        let queues = Box::leak(Box::new(Queues::new()));
        let core = Shared::at(time);
        UsbGadget::new(core.clone(), Memory(core), time.clone(), Identity::development(UNIT), queues)
    };
    time.nap.set(7001);
    let mut gadget = build(&time).unwrap();
    assert!(time.now.get() >= 200_000_000, "both halves of the PHY reset");
    gadget.connect().unwrap();
    let before = time.now.get();
    gadget.disconnect().unwrap();
    assert!(time.now.get() - before >= 3_000_000, "the host sees the port leave");
    time.nap.set(0);
    assert_eq!(build(&time).err(), Some(Error::ClockStalled));

    // The core model checks the time between the end of a transfer and the next one.
    let mut host = Host::enumerated(HIGH);
    host.time.nap.set(7001);
    host.asks(1, 11, 1, 1).unwrap();
    host.asks(1, 11, 1, 1).unwrap();
    // Without time the end is never sure: the port goes away and does not use the memory again.
    host.time.nap.set(0);
    assert_eq!(host.send_setup(SetupPacket::set_interface(1, 1)), Err(Error::ClockStalled));
    assert_eq!((host.gadget.configured(), host.gadget.controller().running()), (false, false));
}

#[test]
fn waits_end() {
    let mut host = Host::attach(HIGH);
    host.core.0.borrow_mut().fault = Some(Fault::hang(Command::StartTransfer, 1));
    host.core.0.borrow_mut().halt_sticks = true;
    let before = host.time.now.get();
    let error = host.send_setup(SetupPacket::get_descriptor(1, 0, 18));
    assert_eq!(error, Err(Error::CommandTimeout { endpoint: 1, command: Command::StartTransfer }));
    assert!(host.time.now.get() - before < 600_000_000);
    // A transfer may run that has no name, and the controller does not halt.
    assert_eq!(host.gadget.poll(), Err(Error::HaltTimeout));
    assert_eq!(host.gadget.disconnect(), Err(Error::HaltTimeout));
    assert!(host.gadget.controller().running());
    // Once it does, everything works again.
    host.core.0.borrow_mut().halt_sticks = false;
    host.core.0.borrow_mut().fault = None;
    host.gadget.connect().unwrap();
    host.bus_reset();
    host.enumerate();
}

#[test]
fn events_decode() {
    let endpoint = |kind| Event::Endpoint { endpoint: 5, kind, status: 2 };
    for (raw, event) in [
        (0x0001, Event::Disconnect),
        (0x0101, Event::Reset),
        (0x0201, Event::ConnectDone),
        (0x3_0301, Event::LinkStatus(Event::LINK_SUSPENDED)),
        (0x0401, Event::Resume),
        (0x0901, Event::Other),
        (5 << 1 | 1 << 6 | 2 << 12, endpoint(EndpointEvent::TransferComplete)),
        (5 << 1 | 2 << 6 | 2 << 12, endpoint(EndpointEvent::TransferInProgress)),
        (5 << 1 | 3 << 6 | 2 << 12, endpoint(EndpointEvent::TransferNotReady)),
    ] {
        assert_eq!(Event::decode(raw), event, "{raw:#x}");
    }
    // The buffer wraps, and an impossible count is no work.
    let mut host = Host::attach(HIGH);
    for _ in 0..3000 {
        host.device_event(9, 0)
    }
    host.enumerate();
    host.core.0.borrow_mut().regs.insert(GEVNTCOUNT, 4100);
    assert_eq!(host.gadget.poll(), Err(Error::EventOverrun));
}

#[test]
fn a_host_enumerates_the_device() {
    let mut host = Host::attach(HIGH);
    let device = host.reads(0x80, 6, 0x100, 0, 64).unwrap();
    assert_eq!(device[..8], [18, 1, 0, 2, 0xef, 2, 1, 64]);
    assert_eq!(host.reads(0x80, 6, 0x100, 0, 8).unwrap(), device[..8]);
    assert_eq!((host.asks(0, 5, 42, 1), host.asks(0, 5, 128, 0)), (Err(UsbError::Stall), Err(UsbError::Stall)));
    assert_eq!(host.asks(0, 9, 1, 0), Err(UsbError::Stall), "no configuration without an address");
    host.asks(0, 5, 42, 0).unwrap();
    assert_eq!(host.core.reg(DCFG) & DCFG_ADDRESS, 42 << 3);

    let config = host.reads(0x80, 6, 0x200, 0, 9).unwrap();
    assert_eq!(usize::from(u16::from_le_bytes([config[2], config[3]])), CONFIG_BYTES);
    let config = host.reads(0x80, 6, 0x200, 0, CONFIG_BYTES as u16).unwrap();
    let (mut at, mut endpoints, mut groups) = (0, Vec::new(), 0);
    while at < config.len() {
        assert!(config[at] >= 2);
        at += usize::from(config[at]);
    }
    assert_eq!(at, CONFIG_BYTES, "the descriptors fill the total length");
    walk_config(&config, |item| match item {
        ConfigItem::Endpoint(e) => endpoints.push((e.address, e.attributes, e.max_packet)),
        ConfigItem::Other { kind: 11, .. } => groups += 1,
        _ => {}
    });
    assert_eq!(groups, 2);
    assert_eq!(endpoints, [(0x81, 3, 16), (0x82, 2, 512), (0x01, 2, 512), (0x83, 3, 16), (0x84, 2, 512), (0x02, 2, 512)]);
    assert!(summarize_config(&config).is_some());
    assert_eq!(usb_cdc_acm::desc::parse(&config, 2).map(|d| (d.control, d.data)), Some((2, 3)));

    host.asks(0, 9, 1, 0).unwrap();
    assert_eq!(host.reads(0x80, 8, 0, 0, 1).unwrap(), [1]);
    assert_eq!(host.core.reg(DALEPENA), 0b11 | 1 << 3 | 1 << 7 | 1 << 9 | 1 << 4, "Ethernet data is off");
    assert!(!host.gadget.link_up());
    host.asks(1, 11, 1, 1).unwrap();
    assert_eq!(host.reads(0x81, 10, 0, 1, 1).unwrap(), [1]);
    assert_eq!(host.core.reg(DALEPENA), 0b10_1011_1111);
    host.asks(0x21, 0x43, 0x0e, 0).unwrap();
    assert_eq!(host.gadget.packet_filter(), PacketFilter(PacketFilter::DIRECTED | PacketFilter::BROADCAST | PacketFilter::ALL_MULTICAST));
    assert_eq!((host.gadget.link_up(), host.gadget.link_mbps()), (true, 480));

    // A reset takes all of it away, and the host starts again.
    host.bus_reset();
    assert_eq!((host.gadget.configured(), host.core.reg(DALEPENA), host.core.reg(DCFG)), (false, 3, 0));
    host.enumerate();
    assert!(host.gadget.configured());
}

#[test]
fn a_report_reads_the_bus_and_changes_nothing() {
    let core = Shared::new();
    let mut gadget = build(&core).unwrap();
    gadget.connect().unwrap();
    core.0.borrow_mut().regs.insert(DSTS, 0x0012_3450);
    let before = (core.0.borrow().regs.clone(), core.0.borrow().commands.len());
    assert_eq!(std::format!("{}", gadget.report()), "configured=false link_up=false mbps=0 dsts=0x00123450 dctl=0x80000000 tx_err=0");
    assert!(before == (core.0.borrow().regs.clone(), core.0.borrow().commands.len()));
    let mut host = Host::attach(FULL);
    host.enumerate();
    let status = host.gadget.status();
    assert_eq!((status.configured, status.link_up, status.link_mbps), (true, host.gadget.link_up(), host.gadget.link_mbps()));
}

#[test]
fn a_watch_tells_each_change_once_and_looks_once_for_a_host() {
    const MS: u64 = 1_000_000;
    let (off, on) = (PortStatus::default(), PortStatus { configured: true, ..PortStatus::default() });
    let up = PortStatus { link_up: true, link_mbps: 480, ..on };
    let mut watch = PortWatch::new(7 * MS);
    assert_eq!((watch.next_ns(off), watch.next_ns(on)), (Some(3_007 * MS), Some(1_007 * MS)));
    let told = |watch: &mut PortWatch, from: u64, to: u64, status: PortStatus| {
        (from..to).filter_map(|ms| watch.polled((7 + ms) * MS, status).map(|news| (ms, news))).collect::<Vec<_>>()
    };
    assert_eq!(told(&mut watch, 0, 9_000, off), [(3_000, News::StillUnconfigured)]);
    assert_eq!(watch.next_ns(off), None);
    assert_eq!(told(&mut watch, 9_000, 9_100, on), [(9_000, News::Changed)]);
    assert_eq!(told(&mut watch, 9_100, 9_200, up), [(9_100, News::Changed)]);
    assert_eq!(told(&mut watch, 9_200, 20_000, off), [(9_200, News::Changed)]);
    // A host in time needs no second look.
    let mut watch = PortWatch::new(7 * MS);
    assert_eq!(told(&mut watch, 0, 9_000, up), [(0, News::Changed)]);
    // An error in every poll.
    let lines = (9_000..11_500).filter(|&ms| watch.polled((7 + ms) * MS, PortStatus { transfer_errors: ms as u32, ..up }).is_some());
    assert_eq!(lines.collect::<Vec<_>>(), [9_000, 10_000, 11_000]);
}

#[test]
fn full_speed_hosts_get_small_packets() {
    let mut host = Host::enumerated(FULL);
    walk_config(&host.config, |item| {
        if let ConfigItem::Endpoint(e) = item {
            assert_eq!(e.max_packet, if e.attributes == 2 { 64 } else { 16 });
        }
    });
    let other = host.reads(0x80, 6, 0x700, 0, 255).unwrap();
    assert_eq!((other[1], other.len()), (7, CONFIG_BYTES));
    assert_eq!(host.reads(0x80, 6, 0x600, 0, 10).unwrap()[..2], [10, 6]);
    // One full packet reaches the reader without a short one behind it.
    assert!(!host.gadget.has_work());
    assert!(host.put_packet(Pipe::AcmOut, &[7; 64]));
    assert!(host.gadget.has_work(), "an event");
    host.gadget.poll().unwrap();
    assert!(host.gadget.has_work(), "its input");
    assert_eq!(host.gadget.read_serial(&mut [0; 100]), 64);
    assert!(!host.gadget.has_work());
    // 128 bytes are whole packets here: the frame ends with an empty one.
    host.asks(1, 11, 1, 1).unwrap();
    assert!(host.gadget.send_frame(&frame(128, 1)));
    host.gadget.poll().unwrap();
    let sizes: Vec<_> = core::iter::from_fn(|| host.take_packet(Pipe::EcmIn)).map(|p| p.len()).collect();
    assert_eq!(sizes, [64, 64, 0]);
}

#[test]
fn control_requests_answer_or_stall() {
    let mut host = Host::enumerated(HIGH);
    assert_eq!(host.reads(0x80, 0, 0, 0, 2).unwrap(), [1, 0]);
    assert_eq!(host.reads(0x80, 6, 0x300, 0, 255).unwrap(), [4, 3, 9, 4]);
    let macs = MacPair::from_unit(UNIT);
    assert_eq!((macs.host[..3].to_vec(), macs.host[0] & 1), (vec![0x02, 0x4d, 0x4b], 0));
    assert_eq!((macs.device[5] ^ macs.host[5], macs), (1, MacPair::from_unit(UNIT)));
    let mut text = vec![26, 3];
    macs.host.iter().for_each(|b| std::format!("{b:02X}").bytes().for_each(|c| text.extend([c, 0])));
    assert_eq!(host.reads(0x80, 6, 0x304, 0x409, 255).unwrap(), text);
    for refused in [
        (0x80, 6, 0x305, 0x409, 255), (0x80, 6, 0xf00, 0, 5), (0x80, 6, 0x301, 0x407, 255),
        (0x80, 6, 0x100, 1, 18), (0x80, 6, 0x200, 0x409, 9), (0x80, 6, 0x600, 1, 10), (0x80, 6, 0x700, 1, 9),
        (0x82, 0, 0, 0x82, 2), (0x81, 10, 0, 4, 1), (0xa1, 0x21, 0, 0, 7), (0xc0, 1, 0, 0, 4),
        // A wrong length, a value or an index where none belongs.
        (0x80, 0, 0, 0, 1), (0x80, 0, 0, 0, 3), (0x80, 0, 1, 0, 2), (0x80, 0, 0, 1, 2), (0x81, 0, 0, 0, 1), (0x82, 0, 0, 0x81, 4),
        (0x80, 8, 0, 0, 2), (0x80, 8, 0, 1, 1), (0x81, 10, 0, 1, 2), (0x81, 10, 1, 1, 1),
        (0xa1, 0x21, 0, 2, 6), (0xa1, 0x21, 0, 2, 8), (0xa1, 0x21, 1, 2, 7),
    ] {
        let (kind, request, value, index, n) = refused;
        assert_eq!(host.reads(kind, request, value, index, n), Err(UsbError::Stall), "{refused:x?}");
    }
    for refused in [(1, 11, 2, 1), (1, 11, 1, 3), (0, 9, 2, 0), (0, 3, 2, 0), (0x21, 0x43, 0, 2), (0x02, 3, 0, 0x01), (0, 9, 1, 1), (0, 9, 0, 2)] {
        let (kind, request, value, index) = refused;
        assert_eq!(host.asks(kind, request, value, index), Err(UsbError::Stall), "{refused:x?}");
    }
    for (length, index, value) in [(6, 2, 0), (8, 2, 0), (7, 0, 0), (7, 2, 1)] {
        host.send_setup(SetupPacket::new(0x21, 0x20, value, index, length)).unwrap();
        assert_eq!(host.gadget.line_coding(), LineCoding::DEFAULT);
        assert!(host.core.0.borrow().stalled(), "{length} {index} {value}");
    }
    // The pipe works after each stall.
    host.asks(0, 9, 0, 0).unwrap();
    assert_eq!((host.gadget.configured(), host.core.reg(DALEPENA)), (false, 3));
}

#[test]
fn a_failed_configuration_is_refused() {
    let mut host = Host::attach(HIGH);
    host.asks(0, 5, 7, 0).unwrap();
    // The third endpoint fails, with two open.
    host.core.0.borrow_mut().fault = Some(Fault { skip: 2, ..Fault::fail(Command::SetResource) });
    let failed = host.send_setup(SetupPacket::set_configuration(1));
    assert!(matches!(failed, Err(Error::CommandFailed { command: Command::SetResource, status: 1, .. })));
    assert_eq!((host.gadget.configured(), host.core.reg(DALEPENA)), (false, 3), "what was open is closed");
    host.core.0.borrow_mut().fault = None;
    host.asks(0, 9, 1, 0).unwrap();
    // So does the second one of a setting, while the serial port's ring runs.
    host.core.0.borrow_mut().fault = Some(Fault { skip: 1, ..Fault::fail(Command::SetResource) });
    assert!(host.send_setup(SetupPacket::set_interface(1, 1)).is_err());
    assert_eq!((host.gadget.configured(), host.core.reg(DALEPENA)), (false, 3));
    assert_eq!(host.written(Pipe::AcmOut, Command::EndTransfer).len(), 1);
    host.core.0.borrow_mut().fault = None;
    host.asks(0, 9, 1, 0).unwrap();
    host.asks(1, 11, 1, 1).unwrap();
}

#[test]
fn a_transfer_that_does_not_end_keeps_its_name() {
    let ep = index(Pipe::EcmOut.address()) as u8;
    let mut host = Host::enumerated(HIGH);
    host.asks(1, 11, 1, 1).unwrap();
    // Once: the unwinding ends the same transfer, and the device is not configured.
    host.core.0.borrow_mut().fault = Some(Fault { times: 1, ..Fault::hang(Command::EndTransfer, ep) });
    let failed = Err(Error::CommandTimeout { endpoint: ep, command: Command::EndTransfer });
    assert_eq!(host.send_setup(SetupPacket::set_interface(1, 0)), failed);
    let ends = host.written(Pipe::EcmOut, Command::EndTransfer);
    assert_eq!((ends.len(), ends[0]), (2, ends[1]));
    assert_eq!((host.gadget.configured(), host.gadget.controller().running(), host.core.reg(DALEPENA)), (false, true, 3));
    host.asks(0, 9, 1, 0).unwrap();
    host.asks(1, 11, 1, 1).unwrap();

    // For good: only a halt helps, and a new connection starts clean.
    host.core.0.borrow_mut().fault = Some(Fault::hang(Command::EndTransfer, ep));
    assert_eq!(host.send_setup(SetupPacket::set_interface(1, 0)), failed);
    assert!(!host.gadget.controller().running() && host.gadget.controller().healthy());
    assert_eq!(host.gadget.poll(), Ok(()));
    host.core.0.borrow_mut().fault = None;
    host.gadget.connect().unwrap();
    host.bus_reset();
    host.enumerate();
    host.asks(1, 11, 1, 1).unwrap();
    assert!(host.put_packet(Pipe::EcmOut, &frame(60, 1)));
    host.gadget.poll().unwrap();
    assert_eq!(received(&mut host), Some(frame(60, 1)));

    // A halt that fails is undone the same way.
    let halted = Some(index(0x84) as u8);
    host.core.0.borrow_mut().fault = Some(Fault { endpoint: halted, ..Fault::fail(Command::SetStall) });
    assert!(host.send_setup(SetupPacket::new(2, 3, 0, 0x84, 0)).is_err());
    assert_eq!((host.gadget.configured(), host.core.reg(DALEPENA)), (false, 3));
    // When the control pipe cannot refuse either, no setup packet would be heard again.
    host.core.0.borrow_mut().fault = Some(Fault::fail(Command::SetStall));
    let failed = Error::CommandFailed { endpoint: 0, command: Command::SetStall, status: 1 };
    assert_eq!(host.send_setup(SetupPacket::new(0x80, 6, 0xf00, 0, 5)), Err(failed));
    assert!(!host.gadget.controller().running());
}

#[test]
fn a_bus_error_never_hides_a_worse_one() {
    let bus_error = |host: &Host, pipe: Pipe| host.core.0.borrow_mut().event((index(pipe.address()) as u32) << 1 | 2 << 6 | 1 << 12);
    let (ecm, acm) = (index(Pipe::EcmOut.address()) as u8, index(Pipe::AcmOut.address()) as u8);
    // The ring that starts over does not start; or a later event of the same poll fails.
    for (fault, error) in [
        (Fault::hang(Command::StartTransfer, ecm), Error::CommandTimeout { endpoint: ecm, command: Command::StartTransfer }),
        (Fault::hang(Command::EndTransfer, acm), Error::CommandTimeout { endpoint: acm, command: Command::EndTransfer }),
    ] {
        let mut host = Host::enumerated(HIGH);
        host.asks(1, 11, 1, 1).unwrap();
        let starts = host.written(Pipe::AcmOut, Command::StartTransfer).len();
        let updates = host.count(Command::UpdateTransfer);
        assert!(host.gadget.send_frame(&frame(60, 1)));
        bus_error(&host, Pipe::EcmOut);
        bus_error(&host, Pipe::AcmOut);
        host.core.0.borrow_mut().fault = Some(fault);
        assert_eq!(host.gadget.poll(), Err(error));
        assert!(!host.gadget.controller().running());
        assert_eq!(host.written(Pipe::AcmOut, Command::StartTransfer).len(), starts, "no ring starts on a lost port");
        if fault.command == Command::EndTransfer {
            assert_eq!(host.count(Command::UpdateTransfer), updates)
        }
        assert_eq!(host.gadget.poll(), Ok(()));
        host.core.0.borrow_mut().fault = None;
        host.gadget.connect().unwrap();
        host.bus_reset();
        host.enumerate();
    }
}

#[test]
fn nothing_uses_a_ring_whose_transfer_did_not_end() {
    let ep = index(Pipe::EcmOut.address()) as u8;
    for fault in [Fault::hang(Command::EndTransfer, ep), Fault { endpoint: Some(ep), ..Fault::fail(Command::EndTransfer) }] {
        // Once or for good: the ring is not trusted after the first time.
        for times in [1, usize::MAX] {
            let mut host = Host::enumerated(HIGH);
            host.asks(1, 11, 1, 1).unwrap();
            // Work for `move_data`, in this ring and in another one.
            assert!(host.put_packet(Pipe::EcmOut, &frame(60, 1)) && host.gadget.send_frame(&frame(60, 2)));
            let mut core = host.core.0.borrow_mut();
            core.event(u32::from(ep) << 1 | 2 << 6 | 1 << 12);
            core.fault = Some(Fault { times, ..fault });
            let (memory, commands) = (core.memory.clone(), core.commands.len());
            drop(core);
            let failed = host.gadget.poll();
            assert!(matches!(failed, Err(Error::CommandTimeout { endpoint, .. } | Error::CommandFailed { endpoint, .. }) if endpoint == ep));
            assert!(!host.gadget.controller().running());
            let core = host.core.0.borrow();
            assert!(core.memory == memory, "no TRB and no buffer is written");
            assert!(core.commands[commands..].iter().all(|c| c.1 & 15 == Command::EndTransfer as u32));
        }
    }
}

#[test]
fn a_reset_or_an_abort_that_cannot_clean_up_leaves_the_bus() {
    let ended = |host: &mut Host, fault: Fault, error: Error| {
        host.core.0.borrow_mut().fault = Some(fault);
        assert_eq!(host.gadget.poll(), Err(error));
        assert!(!host.gadget.controller().running());
        host.core.0.borrow_mut().fault = None;
        host.gadget.connect().unwrap();
        host.bus_reset();
        host.enumerate();
    };
    let failed = |endpoint, command| (
        Fault { endpoint: Some(endpoint), times: 1, ..Fault::fail(command) }, Error::CommandFailed { endpoint, command, status: 1 },
    );
    let mut host = Host::enumerated(HIGH);
    // A disconnect and a reset, while a ring or an answer runs.
    for event in [0, 1] {
        let (fault, error) = failed(index(Pipe::AcmOut.address()) as u8, Command::EndTransfer);
        host.queue_event(event, 0);
        ended(&mut host, fault, error);
        host.send_setup(SetupPacket::get_descriptor(1, 0, 18)).unwrap();
        let (fault, error) = failed(1, Command::EndTransfer);
        host.queue_event(event, 0);
        ended(&mut host, fault, error);
    }
    // The next setup packet has no transfer: after a request, and after one the host gave up.
    for given_up in [false, true] {
        host.send_setup(SetupPacket::new(0, 9, 1, 0, 0)).unwrap();
        host.not_ready(1, 2).unwrap();
        if given_up {
            host.core.0.borrow_mut().supersede(1)
        } else {
            assert!(host.core.0.borrow_mut().packet_out(1, &[], 64))
        }
        let (fault, error) = failed(0, Command::StartTransfer);
        ended(&mut host, fault, error);
    }
}

#[test]
fn a_bus_reset_keeps_the_wait_for_a_setup_packet() {
    let mut host = Host::attach(HIGH);
    let armed = host.count(Command::StartTransfer);
    // Reset, the new speed and the first request, all in one poll.
    host.queue_event(1, 0);
    host.queue_event(2, 0);
    host.queue_setup(SetupPacket::get_descriptor(1, 0, 18));
    host.gadget.poll().unwrap();
    assert_eq!((host.count(Command::EndTransfer), host.count(Command::StartTransfer)), (0, armed + 1), "only the answer");
    let data = host.core.0.borrow_mut().packet_in(1, 64).unwrap();
    assert_eq!(data[..2], [18, 1]);

    // The answer is over, and its event comes behind the reset: it has nothing left to end.
    let mut core = host.core.0.borrow_mut();
    let event = core.take_event();
    core.event(1 | 1 << 8);
    core.event(event);
    drop(core);
    host.gadget.poll().unwrap();
    assert_eq!(host.count(Command::EndTransfer), 0);
    host.enumerate();

    // An answer that is not over ends, and a host that is gone takes nothing else along.
    let ends = host.count(Command::EndTransfer);
    host.send_setup(SetupPacket::get_descriptor(1, 0, 18)).unwrap();
    host.bus_reset();
    assert_eq!(host.count(Command::EndTransfer), ends + 3, "the answer, and the serial port's data and notification rings");
    host.device_event(0, 0);
    let armed = host.count(Command::StartTransfer);
    host.bus_reset();
    assert_eq!((host.count(Command::EndTransfer), host.count(Command::StartTransfer)), (ends + 3, armed));
    host.enumerate();
}

#[test]
fn requests_count_only_after_their_status_stage() {
    let mut host = Host::attach(HIGH);
    let give_up = |host: &mut Host, setup: SetupPacket| {
        host.send_setup(setup).unwrap();
        host.not_ready(1, 2).unwrap();
        host.core.0.borrow_mut().supersede(1);
        host.gadget.poll().unwrap();
    };
    host.asks(0, 5, 7, 0).unwrap();
    give_up(&mut host, SetupPacket::new(0, 5, 42, 0, 0));
    assert_eq!(host.core.reg(DCFG) & DCFG_ADDRESS, 7 << 3);
    give_up(&mut host, SetupPacket::set_configuration(1));
    assert_eq!((host.gadget.configured(), host.core.reg(DALEPENA)), (false, 3));
    host.asks(0, 9, 1, 0).unwrap();
    host.asks(1, 11, 1, 1).unwrap();
    while host.take_packet(Pipe::EcmNotify).is_some() {}
    let running = host.core.reg(DALEPENA);

    // Each change is undone in the controller as well, and data flows on.
    host.asks(2, 3, 0, 0x84).unwrap();
    for setup in [
        SetupPacket::set_configuration(0), SetupPacket::set_configuration(1), SetupPacket::set_interface(1, 0),
        SetupPacket::clear_endpoint_halt(0x84), SetupPacket::new(2, 3, 0, 0x01, 0),
        SetupPacket::new(0x21, 0x43, 0x0e, 0, 0), SetupPacket::new(0x21, 0x22, 3, 2, 0),
    ] {
        give_up(&mut host, setup);
        assert_eq!((host.gadget.configured(), host.gadget.link_up(), host.core.reg(DALEPENA)), (true, true, running), "{setup:?}");
        assert_eq!((host.gadget.packet_filter(), host.gadget.control_lines().dtr), (PacketFilter(0), false));
        assert_eq!(host.reads(0x82, 0, 0, 0x84, 2).unwrap(), [1, 0]);
        host.gadget.write_serial(b"held");
        assert!(host.put_packet(Pipe::EcmOut, &frame(60, 1)), "{setup:?}");
        host.gadget.poll().unwrap();
        assert_eq!((received(&mut host), host.take_packet(Pipe::AcmIn)), (Some(frame(60, 1)), None));
    }
    assert_eq!(host.take_packet(Pipe::EcmNotify).unwrap()[..4], [0xa1, 0, 1, 0], "the host may have missed it");

    // A line coding has a data stage before.
    host.send_setup(SetupPacket::class_interface_out(0x20, 0, 2, 7)).unwrap();
    assert!(host.core.0.borrow_mut().packet_out(0, &[1, 0, 0, 0, 0, 0, 7], 64));
    host.gadget.poll().unwrap();
    host.not_ready(1, 2).unwrap();
    assert_eq!(host.gadget.line_coding(), LineCoding::DEFAULT);
    host.core.0.borrow_mut().supersede(1);
    host.gadget.poll().unwrap();
    assert_eq!(host.reads(0xa1, 0x21, 0, 2, 7).unwrap(), LineCoding::DEFAULT.to_wire());
}

#[test]
fn a_second_status_token_changes_nothing() {
    let mut host = Host::enumerated(HIGH);
    let starts = host.count(Command::StartTransfer);
    host.send_setup(SetupPacket::set_configuration(1)).unwrap();
    let open = host.count(Command::StartTransfer);
    assert!(open > starts);
    for _ in 0..3 {
        host.not_ready(1, 2).unwrap()
    }
    assert_eq!(host.count(Command::StartTransfer), open + 1);
    assert!(host.core.0.borrow_mut().packet_out(1, &[], 64));
    host.gadget.poll().unwrap();
    // And in the other direction, after data to the host.
    host.send_setup(SetupPacket::new(0x80, 8, 0, 0, 1)).unwrap();
    assert_eq!(host.core.0.borrow_mut().packet_in(1, 64).unwrap(), [1]);
    host.gadget.poll().unwrap();
    let starts = host.count(Command::StartTransfer);
    host.not_ready(0, 2).unwrap();
    host.not_ready(0, 2).unwrap();
    assert_eq!(host.count(Command::StartTransfer), starts + 1);
    assert!(host.core.0.borrow_mut().packet_out(0, &[], 64));
    host.gadget.poll().unwrap();
    assert!(host.gadget.configured());
}

#[test]
fn a_refused_answer_leaves_the_running_one_alone() {
    let time = Time::default();
    let core = Shared::at(&time);
    let mut dev = Dwc3::new(core.clone(), Memory(core.clone()), time).unwrap();
    dev.run().unwrap();
    dev.start_data_in(&[5; 64], false).unwrap();
    assert_eq!(dev.start_data_in(&[6; 64], false), Err(Error::ControlBusy { endpoint: 1 }));
    assert_eq!(core.0.borrow_mut().packet_in(1, 64).unwrap(), [5; 64]);
}

/// No answer of the device is 64 bytes long, so this asks the control pipe itself.
#[test]
fn an_answer_with_an_empty_packet_ends_with_that_packet() {
    let start = || {
        let time = Time::default();
        let core = Shared::at(&time);
        let mut dev = Dwc3::new(core.clone(), Memory(core.clone()), time).unwrap();
        dev.run().unwrap();
        dev.start_data_in(&[5; 64], true).unwrap();
        (core, dev)
    };
    let (core, mut dev) = start();
    assert_eq!(core.0.borrow_mut().packet_in(1, 64).unwrap(), [5; 64]);
    assert_eq!(dev.finish_ep0(1, 0), None, "the controller has the second TRB");
    assert!(dev.ep0_armed(1));
    assert_eq!(core.0.borrow_mut().packet_in(1, 64).unwrap(), []);
    assert_eq!(dev.finish_ep0(1, 0), Some(Ep0Done { moved: 64, end: Ep0End::Complete }));
    assert!(!dev.ep0_armed(1));

    // The host gives up at the empty packet, or before the first one.
    for sent in [1, 0] {
        let (core, mut dev) = start();
        for _ in 0..sent {
            core.0.borrow_mut().packet_in(1, 64).unwrap();
        }
        core.0.borrow_mut().supersede(1);
        if sent == 0 {
            // A bus reset may come before the event: nothing is left to end then either.
            let mut dev = start().1;
            let core = dev.registers().clone();
            core.0.borrow_mut().supersede(1);
            dev.end_ep0().unwrap();
            assert!(!dev.ep0_armed(1));
        }
        assert_eq!(dev.finish_ep0(1, 0).map(|done| done.end), Some(Ep0End::SetupPending));
    }
    // Ended between the two packets, it is ended for real.
    let (core, mut dev) = start();
    core.0.borrow_mut().packet_in(1, 64).unwrap();
    dev.end_ep0().unwrap();
    assert_eq!(core.0.borrow().commands.iter().filter(|c| c.1 & 15 == Command::EndTransfer as u32).count(), 1);
}

#[test]
fn a_transfer_that_went_wrong_is_no_data() {
    let mut host = Host::enumerated(HIGH);
    host.asks(1, 11, 1, 1).unwrap();
    // Two packets of the host; what the controller says about the first is changed.
    for (pipe, size) in [(Pipe::EcmOut, 2000), (Pipe::AcmOut, 2000), (Pipe::EcmOut, 1 << 28 | 1476), (Pipe::AcmOut, 4 << 28)] {
        let errors = host.gadget.transfer_errors();
        let trb = host.core.0.borrow_mut().trb(index(pipe.address()));
        assert!(host.put_packet(pipe, &frame(60, 1)) && host.put_packet(pipe, &frame(60, 2)));
        host.core.0.borrow_mut().memory[trb + Trb::SIZE..][..4].copy_from_slice(&u32::to_le_bytes(size));
        host.gadget.poll().unwrap();
        let mut bytes = [0; 100];
        if pipe == Pipe::EcmOut {
            assert_eq!((received(&mut host), received(&mut host)), (Some(frame(60, 2)), None));
        } else {
            assert_eq!((host.gadget.read_serial(&mut bytes), &bytes[..60]), (60, &frame(60, 2)[..]));
        }
        assert_eq!(host.gadget.transfer_errors(), errors + 1);
    }
    // A bus error is reported, and the ring starts over.
    host.core.0.borrow_mut().event(15 << 1 | 2 << 6 | 1 << 12); // no pipe has this endpoint
    host.gadget.poll().unwrap();
    host.core.0.borrow_mut().event((index(0x01) as u32) << 1 | 2 << 6 | 1 << 12);
    assert_eq!(host.gadget.poll(), Err(Error::Transfer { endpoint: 2, status: 1 }));
    assert!(host.put_packet(Pipe::EcmOut, &frame(70, 3)));
    host.gadget.poll().unwrap();
    assert_eq!(received(&mut host), Some(frame(70, 3)));

    // On the control pipe: a setup packet that is too short, one with a bad count, a bus error.
    for (size, status) in [(4, 0), (100, 0), (1 << 28, 0), (0, 1)] {
        let trb = host.core.0.borrow_mut().trb(0);
        host.queue_setup(SetupPacket::set_configuration(0));
        let mut core = host.core.0.borrow_mut();
        core.memory[trb + Trb::SIZE..][..4].copy_from_slice(&u32::to_le_bytes(size));
        let event = core.take_event();
        core.event(event | status << 12);
        drop(core);
        host.gadget.poll().unwrap();
        assert!(host.core.0.borrow().stalled());
        assert_eq!(host.reads(0x80, 8, 0, 0, 1).unwrap(), [1]);
    }
}

#[test]
fn a_damaged_buffer_takes_its_own_frame_only() {
    // 1596 bytes fill a buffer and go on in the next one. Either is damaged, or a good frame's.
    for (len, damaged) in [(1596, 0), (1596, 1), (1536, 0), (1536, 1), (60, 0)] {
        for poll_each in [false, true] {
            let mut host = Host::enumerated(HIGH);
            host.asks(1, 11, 1, 1).unwrap();
            assert!(host.put_packet(Pipe::EcmOut, &frame(70, 1)));
            let first = host.core.0.borrow_mut().trb(index(0x01));
            let data = frame(len, 2);
            let empty = (len % 512 == 0).then_some(&[][..]);
            let (mut buffer, mut hit) = (first, 0);
            for packet in data.chunks(512).chain(empty) {
                let trb = host.core.0.borrow_mut().trb(index(0x01));
                buffer = trb;
                assert!(host.put_packet(Pipe::EcmOut, packet));
                let mut core = host.core.0.borrow_mut();
                let done = core.memory[trb + Trb::CONTROL] & 1 == 0;
                if done && (trb - first) / Trb::BYTES == damaged {
                    // The status alone: the count stays as the controller left it.
                    core.memory[trb + Trb::SIZE + 3] |= 1 << 4;
                    hit += 1;
                }
                drop(core);
                if poll_each {
                    host.gadget.poll().unwrap()
                }
            }
            assert_eq!((hit, (buffer - first) / Trb::BYTES), (1, usize::from(len >= 1536)));
            assert!(host.put_packet(Pipe::EcmOut, &frame(80, 3)));
            host.gadget.poll().unwrap();
            let got = [received(&mut host), received(&mut host), received(&mut host)];
            assert_eq!(got, [Some(frame(70, 1)), Some(frame(80, 3)), None], "{len} {damaged}");
            assert_eq!(host.gadget.transfer_errors(), 1);
        }
    }
    // An impossible residual count (> buffer size) on a middle TRB must NOT clear oversize
    // and leak the final 60-byte tail as a standalone Ethernet frame.
    let mut host = Host::enumerated(HIGH);
    host.asks(1, 11, 1, 1).unwrap();
    let big = frame(3132, 4);
    let first = host.core.0.borrow_mut().trb(index(0x01));
    for packet in big.chunks(512) {
        let trb = host.core.0.borrow_mut().trb(index(0x01));
        assert!(host.put_packet(Pipe::EcmOut, packet));
        let mut core = host.core.0.borrow_mut();
        let done = core.memory[trb + Trb::CONTROL] & 1 == 0;
        if done && (trb - first) / Trb::BYTES == 1 {
            core.memory[trb + Trb::SIZE..][..4].copy_from_slice(&u32::to_le_bytes(2000));
        }
    }
    assert!(host.put_packet(Pipe::EcmOut, &frame(80, 5)));
    host.gadget.poll().unwrap();
    assert_eq!([received(&mut host), received(&mut host)], [Some(frame(80, 5)), None]);
    assert_eq!(host.gadget.transfer_errors(), 1);
}

#[test]
fn frames_to_the_host_that_failed_are_counted() {
    let mut host = Host::enumerated(HIGH);
    host.asks(1, 11, 1, 1).unwrap();
    for (size, errors) in [(0, 0), (1 << 28, 1), (40, 2)] {
        assert!(host.gadget.send_frame(&frame(60, 1)));
        host.gadget.poll().unwrap();
        let trb = host.core.0.borrow_mut().trb(index(0x82));
        assert_eq!(host.take_packet(Pipe::EcmIn), Some(frame(60, 1)));
        host.core.0.borrow_mut().memory[trb + Trb::SIZE..][..4].copy_from_slice(&u32::to_le_bytes(size));
        host.gadget.poll().unwrap();
        host.gadget.poll().unwrap();
        assert_eq!(host.gadget.transfer_errors(), errors);
    }
    // A failed ECM IN TRB followed by SET_INTERFACE(1, 0) in the same poll must still be counted.
    assert!(host.gadget.send_frame(&frame(60, 2)));
    host.gadget.poll().unwrap();
    let trb = host.core.0.borrow_mut().trb(index(0x82));
    assert_eq!(host.take_packet(Pipe::EcmIn), Some(frame(60, 2)));
    host.core.0.borrow_mut().memory[trb + Trb::SIZE..][..4].copy_from_slice(&u32::to_le_bytes(1 << 28));
    host.queue_setup(SetupPacket { request_type: 1, request: 11, value: 0, index: 1, length: 0 });
    host.gadget.poll().unwrap();
    assert_eq!(host.gadget.transfer_errors(), 3);
    // A failed EcmNotify TRB followed by SET_INTERFACE(1, 0) (restarting EcmNotify) must also be counted.
    let mut host = Host::enumerated(HIGH);
    host.asks(1, 11, 1, 1).unwrap();
    let notify_trb = host.core.0.borrow_mut().trb(index(0x81));
    assert!(host.take_packet(Pipe::EcmNotify).is_some());
    host.core.0.borrow_mut().memory[notify_trb + Trb::SIZE..][..4].copy_from_slice(&u32::to_le_bytes(1 << 28));
    host.queue_setup(SetupPacket { request_type: 1, request: 11, value: 0, index: 1, length: 0 });
    host.gadget.poll().unwrap();
    assert_eq!(host.gadget.transfer_errors(), 1);
}

#[test]
fn a_ring_whose_transfer_ended_gets_a_new_one() {
    let mut host = Host::enumerated(HIGH);
    host.asks(1, 11, 1, 1).unwrap();
    // One frame is there and not taken yet; the next buffer is where the new transfer starts.
    assert!(host.put_packet(Pipe::EcmOut, &frame(60, 1)));
    host.core.0.borrow_mut().terminate(index(0x01), 0);
    assert!(!host.put_packet(Pipe::EcmOut, &frame(60, 2)));
    let updates = host.written(Pipe::EcmOut, Command::UpdateTransfer).len();
    host.gadget.poll().unwrap();
    assert_eq!(host.written(Pipe::EcmOut, Command::UpdateTransfer).len(), updates);
    assert!(host.put_packet(Pipe::EcmOut, &frame(60, 2)));
    host.gadget.poll().unwrap();
    assert_eq!((received(&mut host), received(&mut host)), (Some(frame(60, 1)), Some(frame(60, 2))));

    // To the host: with a frame to go, and with none.
    for i in 0..3 {
        assert!(host.gadget.send_frame(&frame(100, i)))
    }
    host.gadget.poll().unwrap();
    assert_eq!(host.take_packet(Pipe::EcmIn).unwrap(), frame(100, 0));
    host.core.0.borrow_mut().terminate(index(0x82), 0);
    host.gadget.poll().unwrap();
    assert_eq!((host.take_packet(Pipe::EcmIn).unwrap(), host.take_packet(Pipe::EcmIn).unwrap()), (frame(100, 1), frame(100, 2)));
    host.core.0.borrow_mut().terminate(index(0x82), 0);
    host.gadget.poll().unwrap();
    assert!(host.gadget.send_frame(&frame(100, 3)));
    host.gadget.poll().unwrap();
    assert_eq!((host.take_packet(Pipe::EcmIn).unwrap(), host.take_packet(Pipe::EcmIn)), (frame(100, 3), None));
}

#[test]
fn an_abandoned_control_transfer_does_not_wedge_the_pipe() {
    let mut host = Host::enumerated(HIGH);
    // The host never comes for the data and sends a new request.
    host.send_setup(SetupPacket::get_descriptor(1, 0, 18)).unwrap();
    host.bus_reset();
    host.enumerate();
    // The host reads data in the status stage: it is at another request already.
    host.send_setup(SetupPacket::set_interface(1, 1)).unwrap();
    host.core.0.borrow_mut().event(1 << 1 | 3 << 6 | 1 << 12);
    host.gadget.poll().unwrap();
    assert_eq!(host.reads(0x80, 8, 0, 0, 1).unwrap(), [1]);
}

#[test]
fn endpoint_halts_restart_the_ring() {
    let mut host = Host::enumerated(HIGH);
    // Three packets wait in the ring, and none may come back after the halt.
    host.gadget.write_serial(&frame(1300, 1));
    host.gadget.poll().unwrap();
    host.asks(2, 3, 0, 0x84).unwrap();
    assert_eq!(host.reads(0x82, 0, 0, 0x84, 2).unwrap(), [1, 0]);
    assert_eq!(host.take_packet(Pipe::AcmIn), None);
    host.asks(2, 1, 0, 0x84).unwrap();
    assert_eq!(host.reads(0x82, 0, 0, 0x84, 2).unwrap(), [0, 0]);
    host.gadget.write_serial(b"after");
    host.gadget.poll().unwrap();
    assert_eq!(host.take_packet(Pipe::AcmIn).unwrap(), b"after");
    assert_eq!(host.take_packet(Pipe::AcmIn), None);

    // A cleared halt cuts a frame off. The whole one before it stays, and the next one is good.
    host.asks(1, 11, 1, 1).unwrap();
    assert!(host.put_packet(Pipe::EcmOut, &frame(60, 1)));
    for _ in 0..3 {
        assert!(host.put_packet(Pipe::EcmOut, &frame(512, 2)))
    }
    host.gadget.poll().unwrap();
    host.asks(2, 1, 0, 0x01).unwrap();
    assert!(host.put_packet(Pipe::EcmOut, &frame(80, 3)));
    host.gadget.poll().unwrap();
    assert_eq!((received(&mut host), received(&mut host), received(&mut host)), (Some(frame(60, 1)), Some(frame(80, 3)), None));
}

#[test]
fn a_link_that_went_down_says_nothing_of_its_past() {
    let mut host = Host::enumerated(HIGH);
    host.asks(1, 11, 1, 1).unwrap();
    // The host did not read the notifications, and turns the link off.
    host.asks(1, 11, 0, 1).unwrap();
    assert_eq!(host.take_packet(Pipe::EcmNotify), None);
    host.asks(1, 11, 1, 1).unwrap();
    assert_eq!(host.take_packet(Pipe::EcmNotify).unwrap(), crate::cdc_ecm::CONNECTED);
    assert_eq!(host.take_packet(Pipe::EcmNotify).unwrap().len(), 16);
    assert_eq!(host.take_packet(Pipe::EcmNotify), None);
}

#[test]
fn our_host_driver_exchanges_frames() {
    let mut net = usb_cdc_net_probe(Host::enumerated(HIGH)).unwrap();
    assert_eq!(net.mac_address(), MacPair::from_unit(UNIT).host);
    assert_eq!(net.max_frame_size(), 1514);
    assert_eq!(net.notification(1), Ok(Notification::Connection(true)));
    assert_eq!(net.notification(1), Ok(Notification::Speed { downstream_bps: 480_000_000, upstream_bps: 480_000_000 }));
    let mut host = net.into_inner();
    host.echo = true;
    let mut net = usb_cdc_net_probe(host).unwrap();
    // Whole packets end with an empty one. More rounds than the ring has buffers.
    for (i, len) in [14, 60, 511, 512, 513, 1024, 1500, 1514].into_iter().cycle().take(100).enumerate() {
        let sent = frame(len, i as u8);
        assert_eq!(net.transmit(&[&sent]), Ok(1));
        let mut back = Vec::new();
        assert_eq!(net.receive(1, |f| back = f.to_vec()), Ok(1));
        assert_eq!(back, sent, "{len} bytes");
    }
}

#[test]
fn frames_pass_without_loss_while_the_stack_is_slow() {
    let mut host = Host::enumerated(HIGH);
    host.asks(1, 11, 1, 1).unwrap();
    // The queue and the ring fill up, then the host waits.
    let mut sent = 0u8;
    while host.put_packet(Pipe::EcmOut, &frame(100, sent)) {
        sent += 1;
        host.gadget.poll().unwrap();
    }
    assert_eq!(usize::from(sent), QUEUE_FRAMES + 32);
    let mut got = Vec::new();
    for _ in 0..10 {
        host.gadget.exchange(|_| None, |f| {
            got.push(f.to_vec());
            true
        });
        host.gadget.poll().unwrap();
    }
    assert_eq!(got, (0..sent).map(|i| frame(100, i)).collect::<Vec<_>>());
    assert!(host.put_packet(Pipe::EcmOut, &frame(100, 0)));

    // The other way: 50 frames in bursts, each taken once and in order.
    let (mut next, mut seen) = (0u8, 0u8);
    while seen < 50 {
        host.gadget.exchange(|out| {
            (next < 50).then(|| {
                out[..200].copy_from_slice(&frame(200, next));
                next += 1;
                200
            })
        }, |_| true);
        host.gadget.poll().unwrap();
        while let Some(packet) = host.take_packet(Pipe::EcmIn) {
            assert_eq!(packet, frame(200, seen));
            seen += 1;
        }
    }
    // A link that is down leaves no stale frame behind.
    host.asks(1, 11, 0, 1).unwrap();
    let mut stale = 3;
    host.gadget.exchange(|_| (stale > 0).then(|| { stale -= 1; 60 }), |_| true);
    assert_eq!((stale, host.gadget.send_frame(&frame(60, 0))), (0, false));
    host.asks(1, 11, 1, 1).unwrap();
    assert_eq!(host.take_packet(Pipe::EcmIn), None);
}

#[test]
fn an_oversize_frame_is_dropped_alone() {
    let mut host = Host::enumerated(HIGH);
    host.asks(1, 11, 1, 1).unwrap();
    let send = |host: &mut Host, len: usize, seed| {
        let data = frame(len, seed);
        let empty = (len % 512 == 0).then_some(&[][..]);
        for packet in data.chunks(512).chain(empty) {
            assert!(host.put_packet(Pipe::EcmOut, packet));
            host.gadget.poll().unwrap();
        }
        data
    };
    let first = send(&mut host, 1514, 1);
    for len in [1515, 1518, 1519, 1536, 4000, 4608, 13] {
        send(&mut host, len, 2);
    }
    let last = send(&mut host, MAX_FRAME, 3);
    assert_eq!((received(&mut host), received(&mut host), received(&mut host)), (Some(first), Some(last), None));
    // The network stack takes no more than this and tries a refused frame again: a longer one must
    // not get to it, or none behind it would.
    send(&mut host, 1518, 4);
    let good = send(&mut host, 60, 5);
    let mut got = Vec::new();
    host.gadget.exchange(|_| None, |f| {
        let fits = f.len() <= makepad_os_core::net_proto::ETH_MAX_FRAME;
        got.extend(fits.then(|| f.to_vec()));
        fits
    });
    assert_eq!(got, [good]);
}

#[test]
fn a_poll_ends_while_the_host_keeps_sending_nothing() {
    let mut host = Host::enumerated(HIGH);
    host.asks(1, 11, 1, 1).unwrap();
    // Each buffer the driver offers comes back at once, so its ring always has one ready.
    for pipe in [Pipe::EcmOut, Pipe::AcmOut] {
        while host.put_packet(pipe, &[]) {}
        host.core.0.borrow_mut().floods = Some(pipe);
        host.gadget.poll().unwrap();
        host.core.0.borrow_mut().floods = None;
    }
}

#[test]
fn full_speed_frames_go_both_ways() {
    let mut host = Host::enumerated(FULL);
    host.asks(1, 11, 1, 1).unwrap();
    assert_eq!(host.gadget.link_mbps(), 12);
    for len in [14, 63, 64, 65, 128, 1500, 1514] {
        let sent = frame(len, len as u8);
        let empty = (len % 64 == 0).then_some(&[][..]);
        for packet in sent.chunks(64).chain(empty) {
            assert!(host.put_packet(Pipe::EcmOut, packet))
        }
        host.gadget.poll().unwrap();
        let back = received(&mut host).unwrap();
        assert_eq!(back, sent);
        assert!(host.gadget.send_frame(&back));
        host.gadget.poll().unwrap();
        let mut got = Vec::new();
        while let Some(packet) = host.take_packet(Pipe::EcmIn) {
            got.extend_from_slice(&packet);
            if packet.len() < 64 {
                break;
            }
        }
        assert_eq!(got, sent, "{len} bytes");
    }
}

#[test]
fn frame_queue_joins_packets() {
    let mut queue = FrameQueue::<2>::new();
    let whole = frame(1024, 9);
    for part in whole.chunks(512) {
        assert!(queue.receive(512, false, |space| space.copy_from_slice(part)));
        assert!(queue.is_empty());
    }
    assert!(queue.receive(0, true, |_| unreachable!()));
    assert_eq!(queue.front(), Some(&whole[..]));
    assert!(queue.push(&frame(14, 0)) && !queue.push(&frame(14, 0)));
    assert!(!queue.receive(20, true, |_| unreachable!()) && !queue.pull(|_| unreachable!()));
    queue.pop();
    assert!(!queue.push(&frame(MAX_FRAME + 1, 0)) && !queue.push(&frame(13, 0)));
    assert!(queue.receive(MAX_FRAME, false, |_| {}) && queue.receive(1, true, |_| unreachable!()));
    assert_eq!((queue.len(), queue.dropped()), (1, 1));
    assert!(queue.pull(|space| Some(space.len())));
    queue.pop();
    assert_eq!(queue.front().map(<[u8]>::len), Some(MAX_FRAME));
}

#[test]
fn our_host_driver_uses_the_serial_port() {
    let mut host = Host::enumerated(HIGH);
    let (mut serial, mut tty) = usb_cdc_acm::driver_probe(&mut host, 2).unwrap();
    let mut state = None;
    serial.poll_notifications(&mut host, 1, |s| state = Some(s.0)).unwrap();
    assert_eq!(state, Some(3), "carrier and DSR");

    assert_eq!(host.gadget.line_coding(), LineCoding::DEFAULT);
    let line = usb_cdc_acm::LineCoding { rate: 1_500_000, stop: usb_cdc_acm::StopBits::Two, parity: usb_cdc_acm::Parity::Even, bits: 7 };
    serial.set_line_coding(&mut host, line, 1).unwrap();
    assert_eq!(serial.line_coding(&mut host, 1), Ok(line));
    assert_eq!(host.gadget.line_coding(), LineCoding { baud: 1_500_000, stop: 2, parity: 2, bits: 7 });
    let bad = &mut [0, 0, 0, 0, 3, 0, 8];
    assert_eq!(host.control(SetupPacket::class_interface_out(0x20, 0, 2, 7), bad), Err(UsbError::Stall));
    serial.set_control_line_state(&mut host, true, false, 1).unwrap();
    assert_eq!((host.gadget.control_lines().dtr, host.gadget.control_lines().rts), (true, false));

    // Both ways, in amounts that wrap the queues.
    for round in 0..20u8 {
        let text = frame(1024, round);
        let mut out = vec![0; 2000];
        assert_eq!(tty.write(&text), Ok(1024));
        while serial.poll_tx(&mut host, 1).unwrap() != 0 {}
        assert_eq!(host.gadget.read_serial(&mut out), 1024);
        assert_eq!(out[..1024], text);
        assert_eq!(host.gadget.write_serial(&text), 1024);
        while serial.poll_rx(&mut host, 1).unwrap_or(0) != 0 {}
        assert_eq!(tty.read(&mut out), Ok(1024));
        assert_eq!(out[..1024], text);
    }
}

#[test]
fn serial_waits_for_readers_on_both_ends() {
    let mut host = Host::attach(HIGH);
    // Written before a host is there, as a boot log is.
    assert_eq!(host.gadget.write_serial(&frame(5000, 3)), 4096);
    host.enumerate();
    let mut log = Vec::new();
    for _ in 0..4 {
        host.gadget.poll().unwrap();
        while let Some(packet) = host.take_packet(Pipe::AcmIn) {
            log.extend(packet)
        }
    }
    assert_eq!(log, frame(5000, 3)[..4096]);
    // Nobody reads: the host is held off with nothing lost.
    let mut sent = 0;
    while host.put_packet(Pipe::AcmOut, &[sent as u8; 512]) {
        sent += 1;
        host.gadget.poll().unwrap();
    }
    assert_eq!(sent, 8 + 8);
    let (mut out, mut got) = ([0; 512], 0);
    while host.gadget.read_serial(&mut out) == 512 {
        assert_eq!(out, [got as u8; 512]);
        got += 1;
        host.gadget.poll().unwrap();
    }
    assert_eq!(got, sent);
}

#[test]
fn byte_queue_wraps() {
    let mut queue = ByteQueue::<8>::new();
    assert_eq!(queue.push(b"abcdef"), 6);
    assert_eq!(queue.pop(&mut [0; 4]), 4);
    assert_eq!((queue.push(b"0123456789"), queue.room()), (6, 0));
    assert!(!queue.append(1, |_, _| unreachable!()));
    let mut out = [0; 9];
    assert_eq!((queue.pop(&mut out), &out[..8]), (8, &b"ef012345"[..]));
    assert!(queue.is_empty());
}

#[test]
fn an_idle_poll_gives_no_commands() {
    let mut host = Host::enumerated(HIGH);
    host.asks(1, 11, 1, 1).unwrap();
    let before = host.count(Command::UpdateTransfer) + host.count(Command::StartTransfer);
    for _ in 0..10 {
        host.gadget.poll().unwrap()
    }
    assert_eq!(host.count(Command::UpdateTransfer) + host.count(Command::StartTransfer), before);
    // A burst costs one command, however many frames it has.
    for i in 0..QUEUE_FRAMES {
        assert!(host.gadget.send_frame(&frame(1514, i as u8)))
    }
    host.gadget.poll().unwrap();
    assert_eq!(host.count(Command::UpdateTransfer) + host.count(Command::StartTransfer), before + 1);
    // Suspend takes the link down and resume brings it back.
    host.device_event(3, 3);
    assert!(!host.gadget.link_up());
    host.device_event(3, 0);
    assert!(host.gadget.link_up());
    // The wake-up event alone does it too.
    host.device_event(3, 3);
    assert!(!host.gadget.link_up());
    host.device_event(4, 0);
    assert!(host.gadget.link_up());
}
