//! Pair the ACM control interface with its own data interface, including composite devices.
use makepad_os_core::usb::{self, ConfigItem, EndpointDesc, IadDesc, SsEpCompanionDesc};
pub type Endpoint = (EndpointDesc, Option<SsEpCompanionDesc>);

#[derive(Clone, Copy, Debug)]
pub struct AcmDescriptor {
    pub control: u8,
    pub data: u8,
    pub data_alt: u8,
    pub cdc_version: u16,
    pub capabilities: u8,
    pub notification: Option<Endpoint>,
    pub bulk_in: Endpoint,
    pub bulk_out: Endpoint,
}

fn contains(iad: IadDesc, n: u8) -> bool {
    n.checked_sub(iad.first_interface).is_some_and(|offset| offset < iad.interface_count)
}
fn usable(ep: EndpointDesc) -> bool {
    ep.ep_num() != 0 && ep.address & 0x70 == 0 && ep.max_packet_size() != 0
}

pub fn parse(config: &[u8], control: u8) -> Option<AcmDescriptor> {
    let mut group = None;
    let mut data_union = None;
    let mut version = None;
    let mut capabilities = None;
    let mut notify = None;
    let mut last_notify = false;
    let mut active = false;
    let mut valid = true;
    usb::walk_config(config, |item| {
        let previous = core::mem::take(&mut last_notify);
        match item {
            ConfigItem::Other { kind: usb::DESC_IAD, body } => {
                if let Some(iad) = usb::parse_iad(body) {
                    if contains(iad, control) {
                        valid &= group.is_none()
                            && iad.function_class == usb::CLASS_CDC
                            && iad.function_subclass == usb::CDC_SUBCLASS_ACM;
                        group = Some(iad);
                    }
                }
            }
            ConfigItem::Interface(i) => {
                active = i.number == control
                    && i.alt == 0
                    && i.class == usb::CLASS_CDC
                    && i.subclass == usb::CDC_SUBCLASS_ACM
            }
            ConfigItem::Other { kind: usb::DESC_CS_INTERFACE, body } if active => match body {
                [_, _, 0, lo, hi, ..] => version = Some(u16::from_le_bytes([*lo, *hi])),
                [_, _, 2, caps, ..] => capabilities = Some(*caps),
                [_, _, 6, master, slave, ..] => {
                    valid &= *master == control && *slave != control && data_union.is_none();
                    data_union = Some(*slave);
                }
                [_, _, 0 | 2 | 6, ..] => valid = false,
                _ => {}
            },
            ConfigItem::Endpoint(ep) if active && ep.is_interrupt_in() => {
                valid &= usable(ep) && notify.is_none();
                notify = Some((ep, None));
                last_notify = true;
            }
            ConfigItem::Other { kind: usb::DESC_SS_EP_COMPANION, body } if previous => {
                if let Some((_, ss)) = &mut notify {
                    *ss = usb::parse_ss_ep_companion(body);
                }
            }
            _ => {}
        }
    });
    let version = version?;
    let capabilities = capabilities?;
    if !valid
        || (group.is_none() && data_union.is_none())
        || group.zip(data_union).is_some_and(|(g, d)| !contains(g, d))
    {
        return None;
    }

    let mut candidate = None;
    let mut input = None;
    let mut output = None;
    let mut selected: Option<AcmDescriptor> = None;
    let mut last = None;
    let mut ambiguous = false;
    let mut finish = |candidate: Option<(u8, u8)>, input: Option<Endpoint>, output: Option<Endpoint>| {
        if let (Some((data, alt)), Some(bulk_in), Some(bulk_out)) = (candidate, input, output) {
            if notify.is_some_and(|(ep, _)| ep.address == bulk_in.0.address) {
                return;
            }
            if let Some(s) = selected {
                if s.data != data {
                    ambiguous = true;
                    return;
                }
                if s.data_alt <= alt {
                    return;
                }
            }
            selected = Some(AcmDescriptor {
                control,
                data,
                data_alt: alt,
                cdc_version: version,
                capabilities,
                notification: notify,
                bulk_in,
                bulk_out,
            });
        }
    };
    usb::walk_config(config, |item| {
        let previous = last.take();
        match item {
            ConfigItem::Interface(i) => {
                finish(candidate, input.take(), output.take());
                let paired = data_union.map_or_else(|| group.is_some_and(|g| contains(g, i.number)), |n| n == i.number);
                candidate =
                    (i.class == usb::CLASS_CDC_DATA && paired && i.number != control).then_some((i.number, i.alt));
            }
            ConfigItem::Endpoint(ep) if candidate.is_some() && usable(ep) => {
                if ep.is_bulk_in() {
                    input = Some((ep, None));
                    last = Some(true);
                }
                if ep.is_bulk_out() {
                    output = Some((ep, None));
                    last = Some(false);
                }
            }
            ConfigItem::Other { kind: usb::DESC_SS_EP_COMPANION, body } => {
                let endpoint = match previous {
                    Some(true) => input.as_mut(),
                    Some(false) => output.as_mut(),
                    None => None,
                };
                if let Some((_, ss)) = endpoint {
                    *ss = usb::parse_ss_ep_companion(body);
                }
            }
            _ => {}
        }
    });
    finish(candidate, input, output);
    if ambiguous {
        None
    } else {
        selected
    }
}
