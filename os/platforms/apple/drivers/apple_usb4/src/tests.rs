//! Host tests on the simulated fabric. Checksum vectors are those of USB4 appendix A.

use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::control::{Control, ControlError, ControlTransport, RouterEvent, Target};
use crate::sim::{self, Sim, CAP, GEN3_X2};
use crate::tunnel::display_mode;
use crate::wire::{crc32c, event, pdf, MAX_PAYLOAD_DW};
use crate::*;

const HUB_A: u64 = 0xb000_0000_0000_000a;
const HUB_B: u64 = 0xb000_0000_0000_000b;
const DEVICE: u64 = 0xd000_0000_0000_000d;
const GIGABIT_5: Bandwidth = Bandwidth { down: 5_000, up: 5_000 };

fn route(adapters: &[u8]) -> Route {
    adapters.iter().fold(Route::HOST, |route, &adapter| route.child(adapter).unwrap())
}

/// Host port 1, hub A, its port 3, hub B, its port 5, a device: routers 0 to 3 of the simulation.
fn chain() -> Sim {
    let mut fabric = Sim::new(sim::host());
    let a = fabric.plug(0, 1, sim::hub(HUB_A));
    let b = fabric.plug(a, 3, sim::hub(HUB_B));
    fabric.plug(b, 5, sim::device(DEVICE));
    fabric
}

fn chain_routes() -> [Route; 3] {
    [route(&[1]), route(&[1, 3]), route(&[1, 3, 5])]
}

fn discovered(fabric: Sim, approved: &[u64]) -> Domain<Sim> {
    let mut domain = Domain::new(fabric);
    approved.iter().for_each(|&uuid| domain.approve_pcie(Uuid(uuid)));
    domain.discover().unwrap();
    domain
}

/// Handles events until the fabric is quiet.
fn settle(domain: &mut Domain<Sim>) -> Vec<Change> {
    let mut changes = Vec::new();
    loop {
        let deadline = domain.transport().now + 30_000;
        match domain.poll(deadline).unwrap() {
            Some(Change::Ignored) => {}
            Some(change) => changes.push(change),
            None => return changes,
        }
    }
}

/// The chain with every tunnel it can carry: USB3 and PCIe on each link, a display at the device.
fn full_chain() -> Domain<Sim> {
    let mut domain = discovered(chain(), &[HUB_A, HUB_B, DEVICE]);
    for device in chain_routes() {
        domain.open_usb3(device, GIGABIT_5).unwrap();
        domain.open_pcie(device, Bandwidth { down: 3_000, up: 3_000 }).unwrap();
    }
    let (source, sink) = display_ends();
    domain.transport().routers[3].adapters.get_mut(&5).unwrap().words[4] |= 1 << 30;
    domain.open_display(source, sink, 1).unwrap();
    domain.transport().check();
    domain
}

fn display_ends() -> (End, End) {
    (End { route: Route::HOST, adapter: 6 }, End { route: route(&[1, 3, 5]), adapter: 5 })
}

fn refusal<V: core::fmt::Debug>(result: Result<V, Error>) -> Refusal {
    match result {
        Err(Error::Refused(refusal)) => refusal,
        other => panic!("not refused: {other:?}"),
    }
}

// Packets

#[test]
fn checksums_match_the_specification() {
    assert_eq!(crc32c(&[0, 0, 0x0400_2000]), 0x2fc9_67ac);
    assert_eq!(crc32c(&[0x8000_0000, 0, 0x0428_2000, 0x1578_8086]), 0x5a9b_0181);
    let access = Access { space: Space::Router, adapter: 0, address: 0, count: 1, sequence: 0 };
    let request = Packet { route: Route::HOST, to_manager: false, body: Body::ReadRequest(access) };
    let frame = Frame::encode(&request).unwrap();
    assert_eq!((frame.pdf(), frame.payload()), (1, &[0, 0, 0x0400_2000, 0x2fc9_67ac][..]));

    // Header vectors, of packets that are not control packets: only the check byte is right.
    for header in [0xd0ff_13d4, 0xf0df_1137, 0x1001_08da] {
        assert_eq!(Frame::from_packet(&[header]), Err(WireError::Header));
    }
    let mut packet = Vec::from([frame.header()]);
    packet.extend(frame.payload());
    assert_eq!(packet[0] >> 8, 0x10_0010);
    assert_eq!(Frame::from_packet(&packet).unwrap(), frame);
    for bit in 0..32 {
        packet[0] ^= 1 << bit;
        assert!(Frame::from_packet(&packet).is_err(), "header bit {bit}");
        packet[0] ^= 1 << bit;
    }
    assert_eq!(Frame::from_packet(&packet[..4]), Err(WireError::Length));
    assert_eq!(Frame::from_packet(&[]), Err(WireError::Length));
}

#[test]
fn every_packet_survives_the_wire_and_no_damaged_one_does() {
    let data: Vec<u32> = (0..60).map(|word| word * 0x0101_0101).collect();
    let access = |count| Access { space: Space::Path, adapter: 63, address: 0x1fc0, count, sequence: 3 };
    let note = |ack| Notification { code: event::ERR_LOCK, info: 63, sequence: true, ack };
    let bodies = [
        (false, Body::ReadRequest(access(60))),
        (true, Body::ReadResponse(access(60), &data)),
        (true, Body::ReadResponse(access(1), &data[..1])),
        (false, Body::WriteRequest(access(60), &data)),
        (true, Body::WriteResponse(access(60))),
        (true, Body::Notification(note(PlugAck::None))),
        (false, Body::Notification(note(PlugAck::Plug))),
        (false, Body::Notification(note(PlugAck::Unplug))),
        (false, Body::NotificationAck),
        (false, Body::EnhancedNotificationAck { sequence: true }),
        (true, Body::HotPlug { adapter: 63, unplug: true }),
        (true, Body::InterDomainRequest(&data)),
        (true, Body::InterDomainResponse(&data[..3])),
    ];
    for (to_manager, body) in bodies {
        let packet = Packet { route: route(&[1, 63, 5, 7, 9]), to_manager, body };
        let frame = Frame::encode(&packet).unwrap();
        assert_eq!(frame.decode(), Ok(packet));
        let mut words = frame.payload().to_vec();
        for length in 0..words.len() {
            let cut = Frame::from_payload(frame.pdf(), &words[..length]).unwrap();
            assert!(cut.decode().is_err(), "cut to {length}");
        }
        for bit in 0..words.len() * 32 {
            words[bit / 32] ^= 1 << (bit % 32);
            assert!(Frame::from_payload(frame.pdf(), &words).unwrap().decode().is_err());
            words[bit / 32] ^= 1 << (bit % 32);
        }
    }
}

#[test]
fn blank_and_ill_formed_packets_are_rejected() {
    for length in 0..=MAX_PAYLOAD_DW {
        for fill in [0, u32::MAX] {
            for pdf in 0..16 {
                let words = [fill; MAX_PAYLOAD_DW];
                let frame = Frame::from_payload(pdf, &words[..length]).unwrap();
                assert!(frame.decode().is_err(), "{length} words of {fill:x}, type {pdf}");
            }
        }
    }
    assert_eq!(Frame::from_payload(1, &[0; 65]), Err(WireError::Length));

    // A correct CRC does not make up for a wrong shape.
    let sealed = |pdf, words: &[u32]| {
        let mut words = words.to_vec();
        words.push(crc32c(&words));
        Frame::from_payload(pdf, &words).unwrap().decode().map(|_| ())
    };
    let up = 1 << 31;
    assert_eq!(sealed(pdf::READ, &[up, 0]), Err(WireError::Length));
    assert_eq!(sealed(pdf::READ, &[up, 0, 2 << 13, 7]), Err(WireError::Length));
    assert_eq!(sealed(pdf::READ, &[up, 0, 61 << 13]), Err(WireError::Range));
    assert_eq!(sealed(pdf::WRITE, &[up, 0, 1 << 13, 7]), Err(WireError::Length));
    assert_eq!(sealed(pdf::HOT_PLUG, &[up, 0, 1, 2]), Err(WireError::Length));
    assert_eq!(sealed(pdf::NOTIFICATION, &[up, 0, 1 << 30]), Err(WireError::Range));
    assert_eq!(sealed(pdf::NOTIFICATION_ACK, &[up, 0, 0]), Err(WireError::Length));
    assert_eq!(sealed(pdf::HOT_PLUG, &[up, 0x0300, 1]), Err(WireError::Route));
    assert_eq!(sealed(9, &[up, 0, 1]), Err(WireError::UnknownType(9)));
    // Reserved bits are ignored.
    assert_eq!(sealed(pdf::HOT_PLUG, &[up | 0x7f00_0000, 0xc1, 0x7fff_ffc1]), Ok(()));
}

#[test]
fn routes_name_a_router_by_the_ports_on_the_way() {
    let deep = route(&[1, 3, 5, 7, 63]);
    assert_eq!((deep.high(), deep.low()), (0x3f, 0x0705_0301));
    assert_eq!(Route::from_words(0x3f, 0x0705_0301), Ok(deep));
    assert_eq!(deep.depth(), Route::MAX_DEPTH);
    assert_eq!(deep.child(1), None);
    assert_eq!(Route::HOST.child(0), None);
    assert_eq!(Route::HOST.child(64), None);
    assert_eq!(deep.parent(), Some((route(&[1, 3, 5, 7]), 63)));
    assert_eq!(Route::HOST.parent(), None);
    assert!(deep.is_within(route(&[1, 3])) && deep.is_within(deep) && deep.is_within(Route::HOST));
    assert!(!deep.is_within(route(&[3])) && !route(&[1]).is_within(deep));
}

// Transactions

#[test]
fn a_transaction_accepts_only_its_own_reply() {
    let mut fabric = chain();
    let words = |value| [value; 1];
    let access = Access { space: Space::Router, adapter: 5, address: 0, count: 1, sequence: 0 };
    // Everything a confused or hostile router could send first.
    fabric.inbox.push_back(Frame::from_payload(1, &[0; 5]).unwrap());
    fabric.inbox.push_back(Frame::from_payload(1, &[u32::MAX; 5]).unwrap());
    fabric.inbox.push_back(Frame::from_payload(1, &[]).unwrap());
    for wrong in [
        Access { sequence: 1, ..access },
        Access { address: 1, ..access },
        Access { space: Space::Adapter, ..access },
    ] {
        fabric.deliver(Route::HOST, Body::ReadResponse(wrong, &words(0xbad)));
    }
    fabric.deliver(route(&[1]), Body::ReadResponse(access, &words(0xbad)));
    fabric.deliver(Route::HOST, Body::ReadResponse(Access { count: 2, ..access }, &[0xbad; 2]));
    fabric.deliver(Route::HOST, Body::WriteResponse(access));
    let stray = |code| {
        Body::Notification(Notification { code, info: 9, sequence: false, ack: PlugAck::None })
    };
    fabric.deliver(route(&[3]), stray(event::ERR_ADP));
    let mut control = Control::new(fabric);
    assert_eq!(control.read_word(Target::router(Route::HOST), 0), Ok(0x4242_1209));
    assert_eq!((control.stats().malformed, control.stats().unmatched), (3, 6));
}

#[test]
fn lost_replies_are_retried_and_silence_ends_in_a_timeout() {
    let mut control = Control::new(chain());
    let host = Target::router(Route::HOST);
    control.transport().lose = 2;
    assert_eq!(control.read_word(host, 0), Ok(0x4242_1209));
    assert_eq!(control.transport().requests, 3);

    control.transport().routers[0].silent = true;
    let start = control.transport().now;
    assert_eq!(control.read_word(host, 0), Err(ControlError::Timeout));
    assert!(control.transport().now - start < 40_000);

    for (target, address, count) in [(host, 0, 0), (host, 0, 61), (host, 0x1fff, 2)] {
        let result = control.read(target, address, &mut [0; 61][..count]);
        assert_eq!(result, Err(ControlError::Request(WireError::Range)));
    }
}

#[test]
fn noise_cannot_hold_a_transaction_open() {
    let mut fabric = Sim::new(sim::host());
    fabric.routers[0].silent = true;
    let junk = Frame::from_payload(3, &[u32::MAX; 4]).unwrap();
    fabric.inbox.extend(core::iter::repeat_n(junk, 20_000));
    let mut control = Control::new(fabric);
    assert_eq!(control.read_word(Target::router(Route::HOST), 0), Err(ControlError::Timeout));
    assert!(control.transport().now < 40_000);
}

#[test]
fn a_flood_of_events_is_bounded() {
    let mut fabric = Sim::new(sim::host());
    for number in 0..1_000u32 {
        let from = Route::from_words(0, number % 63 + 1 | (number / 63 + 1) << 8).unwrap();
        fabric.deliver(from, Body::HotPlug { adapter: 1, unplug: false });
        fabric.deliver(from, Body::HotPlug { adapter: 1, unplug: false });
    }
    let mut control = Control::new(fabric);
    assert!(control.read_word(Target::router(Route::HOST), 0).is_ok());
    assert_eq!(control.stats().dropped_events, 2 * (1_000 - 256));
    let first = RouterEvent::HotPlug { route: route(&[1, 1]), adapter: 1, unplug: false };
    assert_eq!(control.next_event(0), Ok(Some(first)));
}

#[test]
fn a_looping_capability_list_ends() {
    let mut fabric = Sim::new(sim::host());
    fabric.routers[0].adapters.get_mut(&6).unwrap().words[CAP + 2] = CAP as u32 | 9 << 8;
    let mut domain = Domain::new(fabric);
    let looped = SkipReason::Control(ControlError::BadCapabilityList);
    assert_eq!(domain.discover(), Err(Error::HostRouter(looped)));
    assert!(domain.routers().is_empty());
}

// Discovery

#[test]
fn two_hubs_and_a_device_are_discovered() {
    let mut domain = discovered(chain(), &[]);
    let found: Vec<(Route, u64)> = domain.routers().iter().map(|r| (r.route, r.uuid.0)).collect();
    let [a, b, device] = chain_routes();
    assert_eq!(found, [
        (Route::HOST, 0xa000_0000_0000_0001),
        (a, HUB_A),
        (b, HUB_B),
        (device, DEVICE),
    ]);
    assert!(domain.skipped().is_empty());
    let hub = domain.router(b).unwrap();
    assert_eq!((hub.vendor, hub.product, hub.version), (0x1209, 0x4242, Version::V2));
    assert_eq!(hub.ports.iter().map(|p| (p.lane0, p.lane1, p.upstream)).collect::<Vec<_>>(), [
        (1, 2, true),
        (3, 4, false),
        (5, 6, false),
    ]);
    // Protocol adapters pair with ports in order.
    assert_eq!(hub.paired(AdapterKind::PcieDownstream, 5).unwrap().number, 9);
    assert_eq!(hub.paired(AdapterKind::Usb3Downstream, 3).unwrap().number, 11);
    assert!(hub.usb3_on && !hub.pcie_on);
    // The unused adapter 12 of the host is not listed.
    assert_eq!(domain.routers()[0].adapters.len(), 11);
    assert!(settle(&mut domain).is_empty());
}

#[test]
fn routers_that_cannot_join_are_skipped_and_stay_locked() {
    let thunderbolt3 = sim::router(5, 0, 1, &[sim::LANE, sim::LANE]);
    let clone = sim::device(HUB_A);
    let mut claimed = sim::device(6);
    (claimed.words[2], claimed.words[3]) = (0x0301, 1 << 31);
    let blank = sim::device(u64::MAX);
    let one_lane = sim::router(7, 2, 1, &[sim::LANE, sim::PCIE_UP]);
    let no_upstream = sim::router(8, 2, 3, &[sim::LANE, sim::LANE, sim::PCIE_UP]);
    let mut misnumbered = sim::device(9);
    misnumbered.adapters.get_mut(&3).unwrap().words[3] = 4 << 20;
    let mut mute = sim::device(10);
    mute.silent = true;
    for (device, reason) in [
        (thunderbolt3, SkipReason::UnsupportedVersion(0)),
        (clone, SkipReason::DuplicateUuid),
        (claimed, SkipReason::AlreadyEnumerated),
        (blank, SkipReason::BadIdentity),
        (one_lane, SkipReason::BadLayout),
        (no_upstream, SkipReason::BadLayout),
        (misnumbered, SkipReason::BadLayout),
        (mute, SkipReason::Control(ControlError::Timeout)),
    ] {
        let mut fabric = Sim::new(sim::host());
        let hub = fabric.plug(0, 1, sim::hub(HUB_A));
        fabric.plug(hub, 3, device);
        fabric.plug(hub, 5, sim::device(DEVICE));
        let mut domain = discovered(fabric, &[]);
        assert_eq!(domain.skipped(), [Skipped { parent: route(&[1]), port: 3, reason }]);
        // Its neighbour still joins.
        assert!(domain.router(route(&[1, 5])).is_some());
        let port = &domain.transport().routers[hub].adapters[&3];
        assert_eq!(port.words[4] >> 31, 1, "{reason:?}");
        domain.transport().unplug(hub, 3);
        settle(&mut domain);
        assert!(domain.skipped().is_empty());
    }
}

#[test]
fn loops_and_deep_trees_are_cut() {
    let mut fabric = Sim::new(sim::host());
    let mut parent = 0;
    for depth in 1..=6 {
        parent = fabric.plug(parent, 1 + 2 * (depth > 1) as u8, sim::hub(100 + depth));
    }
    let port = fabric.routers[0].adapters.get_mut(&3).unwrap();
    (port.peer, port.words[4]) = (Some(event::ERR_ENUM), port.words[4] | 1 << 30);
    let domain = discovered(fabric, &[]);
    assert_eq!(domain.routers().len(), 6);
    assert_eq!(domain.routers().last().unwrap().route.depth(), 5);
    let reasons: Vec<_> = domain.skipped().iter().map(|s| (s.parent.depth(), s.port, s.reason)).collect();
    assert_eq!(reasons, [(5, 3, SkipReason::TooDeep), (0, 3, SkipReason::NotUpstreamFacing)]);
}

#[test]
fn a_host_router_that_was_not_reset_is_refused() {
    let mut fabric = chain();
    fabric.routers[0].words[3] = 1 << 31;
    let mut domain = Domain::new(fabric);
    assert_eq!(domain.discover(), Err(Error::HostRouter(SkipReason::AlreadyEnumerated)));
    assert_eq!(domain.transport().writes, 0);
}

// Tunnels

#[test]
fn tunnels_connect_their_adapters_and_leave_nothing_behind() {
    let mut domain = full_chain();
    let fabric = domain.transport();
    // Down and up on each link of the chain: host 10/8, hub A 11/8, hub B 12/9 to the device.
    for (source, down, sink, up) in [
        (0, 10, 1, 10),
        (1, 11, 2, 10),
        (2, 12, 3, 4),
        (0, 8, 1, 7),
        (1, 8, 2, 7),
        (2, 9, 3, 3),
    ] {
        assert_eq!(fabric.follow(source, down, 8), Some((sink, up, 8)));
        assert_eq!(fabric.follow(sink, up, 8), Some((source, down, 8)));
    }
    assert_eq!(fabric.follow(0, 6, 9), Some((3, 5, 9)), "video");
    assert_eq!(fabric.follow(0, 6, 8), Some((3, 5, 8)), "AUX to the display");
    assert_eq!(fabric.follow(3, 5, 8), Some((0, 6, 8)), "AUX back");
    // Video takes unflowed buffers at every ingress on its way.
    for (router, adapter) in [(1, 1), (2, 1), (3, 1)] {
        assert_eq!(fabric.routers[router].adapters[&adapter].words[4] & 0x3ff, 18);
    }
    assert_eq!(fabric.routers[0].streams, [6]);

    // Closing the first USB3 tunnel closes those below it.
    let first = domain.tunnels()[0].id();
    let gone = domain.close(first);
    assert_eq!((gone.closed.len(), gone.wedged.len()), (3, 0));
    let rest: Vec<TunnelId> = domain.tunnels().iter().map(Tunnel::id).collect();
    rest.into_iter().for_each(|id| drop(domain.close(id)));
    assert!(domain.tunnels().is_empty());
    let fabric = domain.transport();
    assert_eq!(fabric.live_paths(), []);
    assert_eq!(fabric.routers[0].streams, []);
    for adapter in fabric.routers.iter().flat_map(|router| router.adapters.values()) {
        assert!(adapter.kind == 0 || adapter.kind == sim::LANE || adapter.words[CAP + 2] >> 31 == 0);
        assert_eq!(adapter.words[4] & 0x3ff, 0);
    }
}

#[test]
fn a_usb3_tunnel_needs_the_one_above_it() {
    let mut domain = discovered(chain(), &[]);
    let [a, b, _] = chain_routes();
    assert_eq!(refusal(domain.open_usb3(b, GIGABIT_5)), Refusal::ParentNotTunnelled(a));
    assert_eq!(refusal(domain.open_usb3(route(&[3]), GIGABIT_5)), Refusal::NoRouter(route(&[3])));
    assert_eq!(refusal(domain.open_usb3(Route::HOST, GIGABIT_5)), Refusal::NotSupported(Route::HOST));
    domain.open_usb3(a, GIGABIT_5).unwrap();
    let busy = Refusal::AdapterBusy(End { route: Route::HOST, adapter: 10 });
    assert_eq!(refusal(domain.open_usb3(a, GIGABIT_5)), busy);
    for bandwidth in [Bandwidth { down: 1_499, up: 5_000 }, Bandwidth { down: 5_000, up: 20_001 }] {
        assert_eq!(refusal(domain.open_usb3(b, bandwidth)), Refusal::InvalidBandwidth);
    }
    domain.open_usb3(b, GIGABIT_5).unwrap();
}

#[test]
fn exhausted_bandwidth_is_refused_and_harms_no_tunnel() {
    // 40 Gb/s links, 36 of them for tunnels.
    let mut domain = discovered(chain(), &[HUB_A, HUB_B]);
    let [a, b, _] = chain_routes();
    domain.open_usb3(a, Bandwidth { down: 20_000, up: 10_000 }).unwrap();
    domain.open_pcie(a, Bandwidth { down: 12_000, up: 10_000 }).unwrap();
    domain.open_usb3(b, GIGABIT_5).unwrap();
    let (tunnels, writes) = (domain.tunnels().len(), domain.transport().writes);
    let before = domain.transport().snapshot();

    // Four are left on the first link towards the devices.
    domain.transport().routers[3].adapters.get_mut(&5).unwrap().words[4] |= 1 << 30;
    let before_display = domain.transport().snapshot();
    let (source, sink) = display_ends();
    let link = End { route: Route::HOST, adapter: 1 };
    let short = Refusal::Bandwidth { link, needed: 4_001, available: 4_000 };
    assert_eq!(refusal(domain.open_display(source, sink, 4_001)), short);
    assert_eq!(domain.transport().snapshot(), before_display);
    assert_eq!(domain.tunnels().len(), tunnels);

    // PCIe to hub B asks for more than its link has beside USB3, in one direction only.
    let link = End { route: b, adapter: 1 };
    let short = Refusal::Bandwidth { link, needed: 31_001, available: 31_000 };
    let wanted = Bandwidth { down: 2_000, up: 31_001 };
    assert_eq!(refusal(domain.open_pcie(b, wanted)), short);
    assert_eq!(domain.transport().writes, writes, "a refusal writes nothing");
    assert_ne!(before, before_display);

    let fabric = domain.transport();
    assert_eq!(fabric.follow(0, 10, 8), Some((1, 10, 8)));
    assert_eq!(fabric.follow(0, 8, 8), Some((1, 7, 8)));
    assert_eq!(fabric.follow(1, 11, 8), Some((2, 10, 8)));
    // Exactly what is left still fits.
    domain.open_pcie(b, Bandwidth { down: 2_000, up: 31_000 }).unwrap();
    domain.open_display(source, sink, 1_000).unwrap();
    assert_eq!(domain.tunnels().last().unwrap().reserved(), (2_592, 0));
    domain.transport().check();
}

#[test]
fn exhausted_buffers_and_hops_are_refused() {
    let mut fabric = chain();
    // Two for the control path leave 34 at hub A: 32 for USB3 and two for PCIe, which needs three.
    let lane = fabric.routers[1].adapters.get_mut(&1).unwrap();
    lane.words[4] = lane.words[4] & 0xfffff | 36 << 20;
    // One hop on the way to hub B.
    let lane = fabric.routers[2].adapters.get_mut(&1).unwrap();
    lane.words[5] = 8 | 20 << 11;
    let mut domain = discovered(fabric, &[HUB_A, HUB_B]);
    let [a, b, _] = chain_routes();
    domain.open_usb3(a, GIGABIT_5).unwrap();
    let writes = domain.transport().writes;
    assert_eq!(refusal(domain.open_pcie(a, GIGABIT_5)), Refusal::Buffers(a));
    let (source, _) = display_ends();
    let sink = End { route: b, adapter: 13 };
    assert_eq!(refusal(domain.open_display(source, sink, 1)), Refusal::Buffers(a));
    assert_eq!(domain.transport().writes, writes);

    // Video takes the hop to hub B, and AUX finds none.
    let usb3 = domain.tunnels()[0].id();
    domain.close(usb3);
    assert_eq!(refusal(domain.open_display(source, sink, 1)), Refusal::HopIds);
    domain.open_pcie(a, GIGABIT_5).unwrap();
}

#[test]
fn links_that_are_down_or_half_bonded_carry_no_tunnel() {
    let mut domain = discovered(chain(), &[]);
    let [a, ..] = chain_routes();
    let port = End { route: Route::HOST, adapter: 1 };
    let set = |domain: &mut Domain<Sim>, lane: u8, word: u32| {
        domain.transport().routers[0].adapters.get_mut(&lane).unwrap().words[CAP + 3] = word;
    };
    let one_lane = GEN3_X2 & !(0x3f << 20) | 1 << 20;
    for (state, expected) in [
        (0, Refusal::LinkDown(port)),
        (u32::MAX, Refusal::LinkDown(port)),
        (GEN3_X2 & !(0xf << 26) | 7 << 26, Refusal::LinkDown(port)),
        (GEN3_X2 & !(0xf << 16), Refusal::LinkDown(port)),
        (one_lane, Refusal::LanesNotBonded(port)),
    ] {
        set(&mut domain, 1, state);
        assert_eq!(refusal(domain.open_usb3(a, GIGABIT_5)), expected);
    }
    // With lane 1 switched off, one lane is a link of 20 Gb/s.
    set(&mut domain, 2, 1 << 14);
    let link = End { route: Route::HOST, adapter: 1 };
    assert_eq!(
        refusal(domain.open_usb3(a, Bandwidth { down: 18_001, up: 1_500 })),
        Refusal::Bandwidth { link, needed: 18_001, available: 18_000 }
    );
    domain.open_usb3(a, Bandwidth { down: 18_000, up: 1_500 }).unwrap();
}

#[test]
fn an_asymmetric_link_has_two_capacities() {
    let mut domain = discovered(chain(), &[HUB_A]);
    let [a, ..] = chain_routes();
    let lane = domain.transport().routers[0].adapters.get_mut(&1).unwrap();
    // Gen 4, three transmitters at the host.
    lane.words[CAP + 3] = 0b0010 << 16 | 0b100 << 20 | 2 << 26;
    let link = End { route: a, adapter: 1 };
    assert_eq!(
        refusal(domain.open_pcie(a, Bandwidth { down: 108_000, up: 36_001 })),
        Refusal::Bandwidth { link, needed: 36_001, available: 36_000 }
    );
    domain.open_pcie(a, Bandwidth { down: 108_000, up: 36_000 }).unwrap();
}

// PCIe approval

#[test]
fn an_unapproved_pcie_tunnel_is_refused() {
    let mut domain = discovered(chain(), &[]);
    let before = (domain.transport().snapshot(), domain.transport().writes);
    for (device, uuid) in chain_routes().into_iter().zip([HUB_A, HUB_B, DEVICE]) {
        assert_eq!(refusal(domain.open_pcie(device, GIGABIT_5)), Refusal::PcieNotApproved(Uuid(uuid)));
        assert!(!domain.router(device).unwrap().pcie_on);
    }
    assert_eq!((domain.transport().snapshot(), domain.transport().writes), before);
    for router in &domain.transport().routers[1..] {
        assert_eq!(router.words[5] >> 24 & 1, 0, "the router was told PCIe stays off");
    }
    // USB3 needs no approval, and gives none.
    domain.open_usb3(route(&[1]), GIGABIT_5).unwrap();
    assert_eq!(
        refusal(domain.open_pcie(route(&[1]), GIGABIT_5)),
        Refusal::PcieNotApproved(Uuid(HUB_A))
    );
}

#[test]
fn approval_is_for_one_device_and_not_for_what_is_behind_it() {
    let mut domain = discovered(chain(), &[HUB_A, DEVICE]);
    let [a, b, device] = chain_routes();
    domain.open_pcie(a, GIGABIT_5).unwrap();
    assert_eq!(refusal(domain.open_pcie(b, GIGABIT_5)), Refusal::PcieNotApproved(Uuid(HUB_B)));
    // The device is approved, but hub B between them is not.
    assert_eq!(refusal(domain.open_pcie(device, GIGABIT_5)), Refusal::ParentNotTunnelled(b));
    // Another router answers at the place of the approved one.
    let id = domain.tunnels()[0].id();
    domain.close(id);
    domain.transport().routers[1].words[8] ^= 1;
    assert_eq!(refusal(domain.open_pcie(a, GIGABIT_5)), Refusal::IdentityChanged);
}

#[test]
fn a_late_approval_takes_effect_after_a_reconnect() {
    let mut domain = discovered(chain(), &[]);
    let [a, ..] = chain_routes();
    domain.open_usb3(a, GIGABIT_5).unwrap();
    domain.approve_pcie(Uuid(HUB_A));
    assert_eq!(refusal(domain.open_pcie(a, GIGABIT_5)), Refusal::PcieNeedsReconnect(Uuid(HUB_A)));
    let gone = domain.reset_port(Route::HOST, 1).unwrap();
    assert_eq!((gone.routers.len(), gone.closed.len(), gone.wedged.len()), (3, 1, 0));
    assert_eq!(domain.transport().live_paths(), []);
    let changes = settle(&mut domain);
    assert!(matches!(&changes[..], [Change::Attached { routers, .. }] if routers.contains(&a)));
    domain.open_pcie(a, GIGABIT_5).unwrap();
}

#[test]
fn a_revoked_approval_closes_the_tunnels_it_allowed() {
    let mut domain = full_chain();
    let gone = domain.revoke_pcie(Uuid(HUB_B));
    assert_eq!((gone.closed.len(), gone.wedged.len()), (2, 0), "hub B and the device behind it");
    let fabric = domain.transport();
    assert_eq!(fabric.follow(0, 8, 8), Some((1, 7, 8)));
    assert_eq!((fabric.follow(1, 8, 8), fabric.follow(2, 9, 8)), (None, None));
    let [_, b, _] = chain_routes();
    assert_eq!(refusal(domain.open_pcie(b, GIGABIT_5)), Refusal::PcieNotApproved(Uuid(HUB_B)));
}

// Displays

#[test]
fn a_display_gets_the_fastest_link_that_fits() {
    // Rate and lane codes with Mb/s, from CMG table 6-3 and the example below it.
    assert_eq!(display_mode(3, 2, 36_000), Some((3, 2, 25_920)));
    assert_eq!(display_mode(3, 2, 10_080), Some((2, 1, 8_640)));
    assert_eq!(display_mode(0, 0, u32::MAX), Some((0, 0, 1_296)));
    assert_eq!(display_mode(3, 2, 1_295), None);

    let mut domain = discovered(chain(), &[]);
    let (source, sink) = display_ends();
    assert_eq!(refusal(domain.open_display(source, sink, 1)), Refusal::NoDisplay);
    domain.transport().plug_display(3, 5, true);
    assert_eq!(settle(&mut domain), [Change::DisplayPlugged(sink)]);
    domain.open_display(source, sink, 20_000).unwrap();
    // A second one, at hub B, gets the rest of the shared links.
    let second = (End { adapter: 7, ..source }, End { route: route(&[1, 3]), adapter: 13 });
    domain.transport().routers[2].adapters.get_mut(&13).unwrap().words[CAP + 4] = 1 << 6;
    domain.open_display(second.0, second.1, 1).unwrap();
    let reserved: Vec<u32> = domain.tunnels().iter().map(|tunnel| tunnel.reserved().0).collect();
    assert_eq!(reserved, [25_920, 8_640]);
    let fabric = domain.transport();
    fabric.check();
    // Each source hears of a sink no faster than its reservation, all other capabilities as they are.
    let cap = |router: usize, adapter: u8, word| fabric.routers[router].adapters[&adapter].words[CAP + 2 + word];
    assert_eq!(cap(0, 6, 5), cap(3, 5, 4));
    assert_eq!(cap(0, 7, 5), cap(2, 13, 4) & !(0x7f << 8) | 2 << 8 | 1 << 12);
    assert_eq!(cap(2, 13, 5), cap(0, 7, 4));

    domain.transport().plug_display(3, 5, false);
    let changes = settle(&mut domain);
    assert!(matches!(&changes[..], [Change::DisplayUnplugged(end, gone)]
        if *end == sink && gone.closed.len() == 1));
    let fabric = domain.transport();
    assert_eq!(fabric.follow(0, 7, 9), Some((2, 13, 9)), "the other display is untouched");
    assert_eq!(fabric.routers[1].adapters[&1].words[4] & 0x3ff, 18, "one share of buffers returned");
    assert_eq!(fabric.routers[0].streams, [7]);
}

#[test]
fn a_display_that_fails_to_open_gives_its_stream_back() {
    let mut fabric = chain();
    let sink_adapter = fabric.routers[3].adapters.get_mut(&5).unwrap();
    sink_adapter.words[4] |= 1 << 30;
    // A Thunderbolt 3 display adapter.
    sink_adapter.words[CAP + 6] = sink_adapter.words[CAP + 6] & !0xf | 3;
    let mut domain = discovered(fabric, &[]);
    let (source, sink) = display_ends();
    assert_eq!(refusal(domain.open_display(source, sink, 1)), Refusal::NotSupported(sink.route));
    assert_eq!(domain.transport().routers[0].streams, []);
    domain.transport().routers[0].streams = [20, 21].into();
    let failed = ControlError::OperationFailed { opcode: 0x11, status: Some(1) };
    assert_eq!(domain.open_display(source, sink, 1), Err(Error::Control(failed)));
    assert!(domain.tunnels().is_empty());
    assert_eq!(domain.transport().live_paths(), []);
}

// Removal

#[test]
fn removal_at_any_depth_closes_what_depended_on_it() {
    // The port that is pulled, and what is left of three USB3, three PCIe and one display tunnel.
    for (parent, port, left) in [(0usize, 1u8, 0usize), (1, 3, 2), (2, 5, 4)] {
        let mut domain = full_chain();
        domain.transport().unplug(parent, port);
        let changes = settle(&mut domain);
        let [Change::Detached(gone)] = &changes[..] else { panic!("{changes:?}") };
        assert_eq!((gone.routers.len(), gone.wedged.len()), (3 - parent, 0));
        assert_eq!(gone.closed.len(), 7 - left);
        assert_eq!((domain.routers().len(), domain.tunnels().len()), (1 + parent, left));

        let fabric = domain.transport();
        for link in 0..parent {
            let (usb3, pcie) = [(10, 8), (11, 8)][link];
            assert_eq!(fabric.follow(link, usb3, 8), Some((link + 1, 10, 8)));
            assert_eq!(fabric.follow(link, pcie, 8), Some((link + 1, 7, 8)));
        }
        // Two paths of two hops for each tunnel that is left, and nothing else.
        assert_eq!(fabric.live_paths().len(), left * 4);
        assert_eq!(fabric.routers[0].streams, []);
        fabric.check();

        // The same place can be used again, with all its hops and bandwidth.
        fabric.plug(parent, port, sim::hub(0x77));
        settle(&mut domain);
        let place = match parent {
            0 => route(&[1]),
            _ => chain_routes()[parent],
        };
        domain.open_usb3(place, Bandwidth { down: 20_000, up: 20_000 }).unwrap();
        domain.transport().check();
    }
}

#[test]
fn removal_during_any_request_leaves_nothing_behind() {
    let scenario = |pull_at: u64, parent: usize, port: u8| {
        let mut domain = discovered(chain(), &[HUB_A, HUB_B, DEVICE]);
        domain.transport().routers[3].adapters.get_mut(&5).unwrap().words[4] |= 1 << 30;
        let start = domain.transport().requests;
        domain.transport().hook = Some(Box::new(move |fabric, number| {
            if number == start + pull_at {
                fabric.unplug(parent, port);
            }
        }));
        let [a, b, device] = chain_routes();
        let (source, sink) = display_ends();
        let _ = domain.open_usb3(a, GIGABIT_5);
        let _ = domain.open_pcie(a, GIGABIT_5);
        let _ = domain.open_display(source, sink, 1);
        let _ = domain.open_usb3(b, GIGABIT_5);
        let _ = domain.open_usb3(device, GIGABIT_5);
        let used = domain.transport().requests - start;
        settle(&mut domain);
        for tunnel in domain.tunnels() {
            assert_eq!(tunnel.state(), TunnelState::Open, "pulled at {pull_at}");
        }
        let expected: usize =
            domain.tunnels().iter().map(|t| t.hops().count()).sum();
        let fabric = domain.transport();
        assert_eq!(fabric.live_paths().len(), expected, "pulled at {pull_at}");
        fabric.check();
        if pull_at <= used {
            assert_eq!(domain.routers().len(), 1 + parent, "pulled at {pull_at}");
            assert_eq!(domain.transport().routers[0].streams, []);
        }
        used
    };
    for (parent, port) in [(0, 1), (1, 3), (2, 5)] {
        let requests = scenario(u64::MAX / 2, parent, port);
        assert!(requests > 100);
        for pull_at in 1..=requests {
            scenario(pull_at, parent, port);
        }
    }
}

#[test]
fn a_timeout_during_any_request_takes_the_tunnel_back() {
    // Each request in turn is carried out, but none of its replies arrive.
    let scenario = |lose_at: u64| {
        let mut domain = discovered(chain(), &[HUB_A]);
        domain.transport().routers[3].adapters.get_mut(&5).unwrap().words[4] |= 1 << 30;
        let start = domain.transport().requests;
        domain.transport().hook = Some(Box::new(move |fabric, number| {
            if number == start + lose_at {
                fabric.lose = 3;
            }
        }));
        let [a, ..] = chain_routes();
        let (source, sink) = display_ends();
        let results = [
            domain.open_usb3(a, GIGABIT_5),
            domain.open_pcie(a, GIGABIT_5),
            domain.open_display(source, sink, 1),
        ];
        let used = domain.transport().requests - start;
        let failed = results.iter().filter(|result| result.is_err()).count();
        assert_eq!(failed, (lose_at <= used) as usize, "lost at {lose_at}: {results:?}");
        assert_eq!(domain.tunnels().len(), 3 - failed);
        let expected: usize = domain.tunnels().iter().map(|t| t.hops().count()).sum();
        let display = domain.tunnels().iter().any(|t| t.kind() == TunnelKind::Display);
        let fabric = domain.transport();
        assert_eq!(fabric.live_paths().len(), expected, "lost at {lose_at}");
        assert_eq!(fabric.routers[0].streams.len(), display as usize, "lost at {lose_at}");
        fabric.check();
        used
    };
    for lose_at in 1..=scenario(u64::MAX / 2) {
        scenario(lose_at);
    }
}

#[test]
fn a_router_swapped_unseen_is_replaced() {
    let mut domain = full_chain();
    let fabric = domain.transport();
    fabric.unplug(1, 3);
    fabric.plug(1, 3, sim::device(0x99));
    // The report of the unplug is lost behind an error the port sends for a stray request.
    let error = Notification { code: event::ERR_LOCK, info: 3, sequence: false, ack: PlugAck::None };
    fabric.deliver(route(&[1]), Body::Notification(error));
    let change = domain.poll(0).unwrap();
    let Some(Change::Replaced { gone, routers, skipped }) = change else { panic!("{change:?}") };
    assert_eq!((gone.routers.len(), gone.closed.len()), (2, 5));
    assert_eq!((routers, skipped), ([route(&[1, 3])].into(), [].into()));
    assert_eq!(domain.router(route(&[1, 3])).unwrap().uuid, Uuid(0x99));
}

#[test]
fn repeated_and_meaningless_reports_change_nothing() {
    let mut domain = full_chain();
    let [a, b, device] = chain_routes();
    let before = domain.transport().writes;
    for (from, adapter, unplug) in [
        (Route::HOST, 1, false),
        (Route::HOST, 2, true),
        (a, 1, true),
        (a, 63, true),
        (b, 7, true),
        (device, 3, true),
        (route(&[3, 3]), 1, true),
        (route(&[3, 3]), 1, false),
    ] {
        domain.transport().deliver(from, Body::HotPlug { adapter, unplug });
        assert_eq!(domain.poll(0).unwrap(), Some(Change::Ignored));
    }
    assert_eq!((domain.transport().writes, domain.tunnels().len()), (before, 7));
}

#[test]
fn a_path_that_does_not_drain_keeps_its_reservation() {
    let mut domain = discovered(chain(), &[]);
    let [a, ..] = chain_routes();
    let bandwidth = Bandwidth { down: 20_000, up: 20_000 };
    let id = domain.open_usb3(a, bandwidth).unwrap();
    domain.transport().routers[1].adapters.get_mut(&1).unwrap().stuck = true;
    assert_eq!(domain.close(id).wedged, [id]);
    assert_eq!(domain.tunnel(id).unwrap().state(), TunnelState::Wedged);
    let busy = Refusal::AdapterBusy(End { route: Route::HOST, adapter: 10 });
    assert_eq!(refusal(domain.open_usb3(a, bandwidth)), busy);
    // A wedged tunnel feeds nothing below it.
    assert_eq!(refusal(domain.open_usb3(route(&[1, 3]), bandwidth)), Refusal::ParentNotTunnelled(a));

    domain.transport().routers[1].adapters.get_mut(&1).unwrap().stuck = false;
    assert_eq!(domain.close(id).closed, [id]);
    let closed = domain.transport().now;
    domain.open_usb3(a, bandwidth).unwrap();
    assert!(domain.transport().now_us() >= closed + 499_000, "USB3 adapters rest between tunnels");
}
