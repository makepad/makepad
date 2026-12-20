//! The printer-class interfaces of a configuration. One interface may offer
//! several protocols as alternate settings, so a channel is an (interface,
//! alternate) pair with its bulk pipes.

use alloc::vec::Vec;
use makepad_os_core::usb::{self, ConfigItem, EndpointDesc, SsEpCompanionDesc};

pub const CLASS_PRINTER: u8 = 0x07;
pub const SUBCLASS_PRINTER: u8 = 0x01;
pub const PROTOCOL_UNIDIRECTIONAL: u8 = 0x01;
pub const PROTOCOL_BIDIRECTIONAL: u8 = 0x02;
pub const PROTOCOL_IPP: u8 = 0x04;
/// IPP-over-USB interfaces claimed: one for a streaming job, the rest for
/// questions asked while it runs.
pub const MAX_IPP_CHANNELS: usize = 3;

pub type Pipe = (EndpointDesc, Option<SsEpCompanionDesc>);

#[derive(Clone, Copy)]
pub struct Interface {
    pub number: u8,
    pub alt: u8,
    /// Absent on a unidirectional printer.
    pub input: Option<Pipe>,
    pub output: Pipe,
}

/// What a printer offers.
#[derive(Default)]
pub struct Functions {
    /// At most one per interface number.
    pub ipp: Vec<Interface>,
    /// The raw interface, bidirectional where there is one.
    pub raw: Option<Interface>,
}

fn valid(ep: EndpointDesc) -> bool {
    ep.address & 0x70 == 0 && ep.ep_num() != 0 && (1..=1024).contains(&ep.max_packet_size())
}

#[derive(Clone, Copy)]
struct Candidate {
    number: u8,
    alt: u8,
    protocol: u8,
    input: Option<Pipe>,
    output: Option<Pipe>,
}

fn candidates(config: &[u8]) -> Vec<Candidate> {
    let mut found: Vec<Candidate> = Vec::new();
    let mut active = false;
    // the endpoint a companion descriptor would belong to
    let mut last_in = None;
    usb::walk_config(config, |item| match item {
        ConfigItem::Interface(i) => {
            active = i.class == CLASS_PRINTER && i.subclass == SUBCLASS_PRINTER;
            last_in = None;
            if active {
                found.push(Candidate { number: i.number, alt: i.alt, protocol: i.protocol, input: None, output: None });
            }
        }
        ConfigItem::Endpoint(ep) if active => {
            last_in = None;
            let Some(candidate) = found.last_mut() else { return };
            if !valid(ep) {
                return;
            }
            if ep.is_bulk_in() && candidate.input.is_none() {
                candidate.input = Some((ep, None));
                last_in = Some(true);
            } else if ep.is_bulk_out() && candidate.output.is_none() {
                candidate.output = Some((ep, None));
                last_in = Some(false);
            }
        }
        ConfigItem::Other { kind: usb::DESC_SS_EP_COMPANION, body } if active => {
            let Some(candidate) = found.last_mut() else { return };
            let pipe = match last_in {
                Some(true) => candidate.input.as_mut(),
                Some(false) => candidate.output.as_mut(),
                None => None,
            };
            if let Some(pipe) = pipe {
                pipe.1 = usb::parse_ss_ep_companion(body);
            }
            last_in = None;
        }
        // a short interface descriptor ends the previous interface
        ConfigItem::Other { kind: usb::DESC_INTERFACE, .. } => active = false,
        _ => last_in = None,
    });
    found
}

/// The printer interfaces in `config`; `None` when there is no usable one.
pub fn find(config: &[u8]) -> Option<Functions> {
    let mut functions = Functions::default();
    let all = candidates(config);
    let complete = |c: &Candidate, both: bool| {
        let output = c.output?;
        if both && c.input.is_none() {
            return None;
        }
        Some(Interface { number: c.number, alt: c.alt, input: c.input, output })
    };
    let mut used: Vec<u8> = Vec::new();
    for c in all.iter().filter(|c| c.protocol == PROTOCOL_IPP) {
        let Some(interface) = complete(c, true) else { continue };
        if functions.ipp.len() == MAX_IPP_CHANNELS || functions.ipp.iter().any(|i| i.number == c.number) {
            continue;
        }
        // two channels on one endpoint would mix their byte streams
        let endpoints = [interface.output.0.address, interface.input.map_or(0, |p| p.0.address)];
        if endpoints.iter().any(|e| used.contains(e)) {
            continue;
        }
        used.extend(endpoints);
        functions.ipp.push(interface);
    }
    for protocol in [PROTOCOL_BIDIRECTIONAL, PROTOCOL_UNIDIRECTIONAL] {
        if functions.raw.is_some() {
            break;
        }
        functions.raw = all
            .iter()
            .filter(|c| c.protocol == protocol)
            .find_map(|c| complete(c, protocol == PROTOCOL_BIDIRECTIONAL));
    }
    (!functions.ipp.is_empty() || functions.raw.is_some()).then_some(functions)
}
