//! Pair the communication and data interfaces by their CDC Union descriptor.
//! An IAD, when present, also bounds the interfaces belonging to this function.
use makepad_os_core::usb::{self, ConfigItem, EndpointDesc, InterfaceDesc, SsEpCompanionDesc};

pub(crate) type Pipe = (EndpointDesc, Option<SsEpCompanionDesc>);

pub(crate) struct Function {
    pub comm: u8,
    pub data: u8,
    pub alt: u8,
    pub input: EndpointDesc,
    pub output: EndpointDesc,
    pub notify: Option<Pipe>,
    pub mac_index: u8,
    pub max_frame: usize,
    pub ncm: Option<(u16, u8)>, // bcdNcmVersion, bmNetworkCapabilities
}

fn valid_ep(ep: EndpointDesc) -> bool {
    ep.address & 0x70 == 0 && ep.ep_num() != 0 && (1..=1024).contains(&ep.max_packet_size())
}

pub(crate) fn find(config: &[u8]) -> Option<Function> {
    let mut comm = None;
    let mut association = None;
    let mut active = false;
    let mut slave = None;
    let mut ethernet = None;
    let mut ncm = None;
    let mut notify: Option<Pipe> = None;
    let mut after_notify = false;
    usb::walk_config(config, |item| {
        let companion = core::mem::take(&mut after_notify);
        match item {
            ConfigItem::Other { kind: usb::DESC_IAD, body } if comm.is_none() => {
                association = usb::parse_iad(body);
            }
            ConfigItem::Interface(i) => {
                active = comm.is_none()
                    && i.alt == 0
                    && i.class == usb::CLASS_CDC
                    && matches!(i.subclass, usb::CDC_SUBCLASS_ECM | usb::CDC_SUBCLASS_NCM);
                if active {
                    comm = Some(i);
                    association = association
                        .filter(|a| i.number >= a.first_interface && i.number - a.first_interface < a.interface_count);
                }
            }
            ConfigItem::Other { kind: usb::DESC_INTERFACE | usb::DESC_IAD, .. } => active = false,
            ConfigItem::Other { kind: usb::DESC_CS_INTERFACE, body } if active => match body {
                [_, _, 6, master, data, ..] if comm.is_some_and(|i| i.number == *master) => slave = Some(*data),
                [_, _, 0x0f, index, _, _, _, _, lo, hi, _, _, _, ..] => {
                    ethernet = Some((*index, u16::from_le_bytes([*lo, *hi])))
                }
                [_, _, 0x1a, lo, hi, caps, ..] => ncm = Some((u16::from_le_bytes([*lo, *hi]), *caps)),
                _ => {}
            },
            ConfigItem::Endpoint(ep) if active && valid_ep(ep) && ep.is_interrupt_in() => {
                notify = Some((ep, None));
                after_notify = true;
            }
            ConfigItem::Other { kind: usb::DESC_SS_EP_COMPANION, body } if companion => {
                if let Some((_, ss)) = &mut notify {
                    *ss = usb::parse_ss_ep_companion(body);
                }
            }
            _ => {}
        }
    });
    let comm = comm?;
    let data = slave?;
    let (mac_index, segment) = ethernet?;
    if data == comm.number || segment < 14 {
        return None;
    }
    if let Some(a) = association {
        if a.first_interface != comm.number
            || a.function_class != usb::CLASS_CDC
            || a.function_subclass != comm.subclass
            || data < a.first_interface
            || data - a.first_interface >= a.interface_count
        {
            return None;
        }
    }
    let ncm = if comm.subclass == usb::CDC_SUBCLASS_NCM { Some(ncm?) } else { None };
    let mut alt = None;
    let mut input = None;
    let mut output = None;
    let mut result = None;
    let mut finish = |alt, input, output| {
        if let (None, Some(alt), Some(input), Some(output)) = (&result, alt, input, output) {
            let max_frame = if ncm.is_some() { usize::from(segment) } else { usize::from(segment).min(1514) };
            result = Some(Function { comm: comm.number, data, alt, input, output, notify, mac_index, max_frame, ncm });
        }
    };
    usb::walk_config(config, |item| match item {
        ConfigItem::Interface(InterfaceDesc { number, alt: setting, class, .. }) => {
            finish(alt, input, output);
            alt = (number == data && class == usb::CLASS_CDC_DATA && setting != 0).then_some(setting);
            input = None;
            output = None;
        }
        ConfigItem::Endpoint(ep) if alt.is_some() => {
            if !valid_ep(ep)
                || (ep.is_bulk_in() && input.replace(ep).is_some())
                || (ep.is_bulk_out() && output.replace(ep).is_some())
            {
                alt = None;
            }
        }
        ConfigItem::Other { kind: usb::DESC_INTERFACE, .. } => alt = None,
        _ => {}
    });
    finish(alt, input, output);
    result
}
