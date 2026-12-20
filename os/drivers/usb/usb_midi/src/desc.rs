//! USB-MIDI 1.0 streaming descriptors. A cable number indexes one endpoint's jack list.
use alloc::vec::Vec;
use makepad_os_core::usb::{self, ConfigItem, EndpointDesc, SsEpCompanionDesc};

#[derive(Debug, Clone)]
pub struct Jack {
    pub id: u8,
    pub embedded: bool,
    pub input: bool,
    pub sources: Vec<(u8, u8)>,
}
#[derive(Debug, Clone)]
pub struct MidiEndpoint {
    pub ep: EndpointDesc,
    pub companion: Option<SsEpCompanionDesc>,
    pub jacks: Vec<u8>,
}
#[derive(Debug)]
pub struct MidiStreaming {
    pub number: u8,
    pub alt: u8,
    pub jacks: Vec<Jack>,
    pub endpoints: Vec<MidiEndpoint>,
}

pub fn parse(config: &[u8], number: u8, alt: u8) -> Option<MidiStreaming> {
    let mut desc = MidiStreaming { number, alt, jacks: Vec::new(), endpoints: Vec::new() };
    let mut active = false;
    let mut header = false;
    let mut valid = true;
    let mut last = None;
    usb::walk_config(config, |item| {
        if !valid {
            return;
        }
        match item {
            ConfigItem::Interface(i) => {
                active = i.number == number
                    && i.alt == alt
                    && i.class == usb::CLASS_AUDIO
                    && i.subclass == usb::AUDIO_SUBCLASS_MIDI
                    && i.protocol == 0;
                last = None;
            }
            ConfigItem::Other { kind: usb::DESC_CS_INTERFACE, body } if active => {
                last = None;
                match body {
                    [_, _, 1, lo, hi, _, _, ..] => {
                        header = u16::from_le_bytes([*lo, *hi]) == 0x0100;
                    }
                    [_, _, kind @ (2 | 3), ty @ (1 | 2), id, tail @ ..] if *id != 0 => {
                        if desc.jacks.iter().any(|j| j.id == *id) {
                            valid = false;
                            return;
                        }
                        let mut sources = Vec::new();
                        if *kind == 2 {
                            if tail.len() != 1 {
                                valid = false;
                                return;
                            }
                        } else {
                            let Some((&pins, rest)) = tail.split_first() else {
                                valid = false;
                                return;
                            };
                            if pins == 0 || rest.len() != usize::from(pins) * 2 + 1 {
                                valid = false;
                                return;
                            }
                            sources.extend(rest.chunks_exact(2).map(|p| (p[0], p[1])));
                        }
                        desc.jacks.push(Jack { id: *id, embedded: *ty == 1, input: *kind == 2, sources });
                    }
                    [_, _, 1..=3, ..] => valid = false,
                    _ => {}
                }
            }
            ConfigItem::Endpoint(ep) if active => {
                last = None;
                if !ep.is_bulk_in() && !ep.is_bulk_out() {
                    return;
                }
                if ep.ep_num() == 0
                    || ep.address & 0x70 != 0
                    || ep.max_packet_size() < 4
                    || ep.max_packet_size() % 4 != 0
                    || desc.endpoints.iter().any(|e| e.ep.address == ep.address)
                {
                    valid = false;
                    return;
                }
                last = Some(desc.endpoints.len());
                desc.endpoints.push(MidiEndpoint { ep, companion: None, jacks: Vec::new() });
            }
            ConfigItem::Other { kind: usb::DESC_SS_EP_COMPANION, body } if active => {
                if let Some(i) = last {
                    desc.endpoints[i].companion = usb::parse_ss_ep_companion(body);
                }
            }
            ConfigItem::Other { kind: usb::DESC_CS_ENDPOINT, body } if active => {
                let Some(i) = last.take() else {
                    valid = false;
                    return;
                };
                if let [_, _, 1, count @ 1..=16, ids @ ..] = body {
                    if ids.len() != usize::from(*count) {
                        valid = false;
                        return;
                    }
                    for &id in ids {
                        let jacks = &mut desc.endpoints[i].jacks;
                        if jacks.contains(&id) {
                            valid = false;
                            return;
                        }
                        jacks.push(id);
                    }
                } else {
                    valid = false;
                }
            }
            _ => {}
        }
    });
    let linked = desc.endpoints.iter().all(|e| {
        !e.jacks.is_empty()
            && e.jacks.iter().all(|id| desc.jacks.iter().any(|j| j.id == *id && j.embedded && j.input == e.ep.is_out()))
    });
    (header && valid && linked && !desc.endpoints.is_empty()).then_some(desc)
}
