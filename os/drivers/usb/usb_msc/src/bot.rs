//! USB Mass Storage Bulk-Only Transport. A failed reset keeps the transport
//! closed to further CBWs until all three recovery operations succeed.
use makepad_os_core::safe_hw::{UsbDeviceCap, UsbError};
use makepad_os_core::usb::{self, ConfigItem, EndpointDesc, SetupPacket, SsEpCompanionDesc};

const TIMEOUT_MS: u32 = 5000;
type Pipe = (EndpointDesc, Option<SsEpCompanionDesc>);

fn find_interface(config: &[u8]) -> Option<(u8, [Pipe; 2])> {
    let mut candidate = None;
    let mut pipes: [Option<Pipe>; 2] = [None; 2];
    let mut previous = None;
    let mut found = None;
    let mut finish = |number: Option<u8>, pipes: [Option<Pipe>; 2]| {
        if let (None, Some(number), [Some(input), Some(output)]) = (&found, number, pipes) {
            found = Some((number, [input, output]));
        }
    };
    usb::walk_config(config, |item| {
        let last = previous.take();
        match item {
            ConfigItem::Interface(i) => {
                finish(candidate, pipes);
                pipes = [None; 2];
                candidate = (i.alt == 0
                    && (i.class, i.subclass, i.protocol)
                        == (usb::CLASS_MSC, usb::MSC_SUBCLASS_SCSI, usb::MSC_PROTO_BOT))
                    .then_some(i.number);
            }
            ConfigItem::Endpoint(ep) if candidate.is_some() && (ep.is_bulk_in() || ep.is_bulk_out()) => {
                let idx = usize::from(ep.is_out());
                if ep.ep_num() == 0 || ep.address & 0x70 != 0 || ep.max_packet_size() == 0 || pipes[idx].is_some() {
                    candidate = None;
                } else {
                    pipes[idx] = Some((ep, None));
                    previous = Some(idx);
                }
            }
            ConfigItem::Other { kind: usb::DESC_SS_EP_COMPANION, body } => {
                if let Some((_, ss)) = last.and_then(|idx: usize| pipes[idx].as_mut()) {
                    *ss = usb::parse_ss_ep_companion(body);
                }
            }
            ConfigItem::Other { kind: usb::DESC_INTERFACE, .. } => candidate = None,
            _ => {}
        }
    });
    finish(candidate, pipes);
    found
}

pub(crate) enum Data<'a> {
    None,
    In(&'a mut [u8]),
    Out(&'a [u8]),
}

impl Data<'_> {
    pub fn len(&self) -> usize {
        match self {
            Self::None => 0,
            Self::In(b) => b.len(),
            Self::Out(b) => b.len(),
        }
    }

    pub fn reborrow(&mut self) -> Data<'_> {
        match self {
            Self::None => Data::None,
            Self::In(buf) => Data::In(buf),
            Self::Out(buf) => Data::Out(buf),
        }
    }
}

#[derive(Debug)]
pub(crate) enum Error {
    Transport(UsbError),
    CommandFailed,
}

impl From<UsbError> for Error {
    fn from(error: UsbError) -> Self {
        Self::Transport(error)
    }
}

pub(crate) struct Bot<D> {
    pub dev: D,
    interface: u8,
    input: u8,
    output: u8,
    lun: u8,
    pub max_lun: u8,
    tag: u32,
    needs_reset: bool,
}

impl<D: UsbDeviceCap> Bot<D> {
    pub fn bind(mut dev: D, lun: u8) -> Result<Self, UsbError> {
        let (interface, pipes) = find_interface(dev.config_desc()).ok_or(UsbError::InvalidArg)?;
        dev.configure_endpoints(&pipes)?;
        let mut reply = [0];
        let setup = SetupPacket::class_interface_in(0xfe, 0, interface.into(), 1);
        let max_lun = match dev.control_transfer(setup, &mut reply, TIMEOUT_MS) {
            Ok(1) => reply[0].min(15),
            Err(UsbError::Stall) => 0,
            Ok(_) => return Err(UsbError::Io),
            Err(e) => return Err(e),
        };
        if lun > max_lun {
            return Err(UsbError::InvalidArg);
        }
        Ok(Self {
            dev,
            interface,
            input: pipes[0].0.address,
            output: pipes[1].0.address,
            lun,
            max_lun,
            tag: 0,
            needs_reset: false,
        })
    }

    fn reset_recovery(&mut self) -> Result<(), UsbError> {
        self.needs_reset = true;
        let setup = SetupPacket::class_interface_out(0xff, 0, self.interface.into(), 0);
        if self.dev.control_transfer(setup, &mut [], TIMEOUT_MS)? != 0 {
            return Err(UsbError::Io);
        }
        self.dev.reset_endpoint(self.input)?;
        self.dev.reset_endpoint(self.output)?;
        self.needs_reset = false;
        Ok(())
    }

    fn recover(&mut self, reason: UsbError) -> Error {
        if reason == UsbError::Disconnected {
            self.needs_reset = true;
            return reason.into();
        }
        self.reset_recovery().err().unwrap_or(reason).into()
    }

    pub fn command(&mut self, cdb: &[u8], data: Data<'_>) -> Result<usize, Error> {
        let len = u32::try_from(data.len()).map_err(|_| UsbError::InvalidArg)?;
        if cdb.is_empty() || cdb.len() > 16 {
            return Err(UsbError::InvalidArg.into());
        }
        if self.needs_reset {
            self.reset_recovery()?;
        }
        self.tag = self.tag.wrapping_add(1);
        let mut cbw = [0; 31];
        cbw[..4].copy_from_slice(b"USBC");
        cbw[4..8].copy_from_slice(&self.tag.to_le_bytes());
        cbw[8..12].copy_from_slice(&len.to_le_bytes());
        cbw[12] = if matches!(data, Data::In(_)) { 0x80 } else { 0 };
        cbw[13] = self.lun;
        cbw[14] = cdb.len() as u8;
        cbw[15..15 + cdb.len()].copy_from_slice(cdb);
        match self.dev.bulk_out(self.output, &cbw, TIMEOUT_MS) {
            Ok(31) => {}
            Ok(_) => return Err(self.recover(UsbError::Io)),
            Err(e) => return Err(self.recover(e)),
        }

        let (ep, count) = match data {
            Data::None => (0, Ok(0)),
            Data::In(buf) => (self.input, self.dev.bulk_in(self.input, buf, TIMEOUT_MS)),
            Data::Out(buf) => (self.output, self.dev.bulk_out(self.output, buf, TIMEOUT_MS)),
        };
        let transferred = match count {
            Ok(n) if n <= len as usize => n,
            Ok(_) => return Err(self.recover(UsbError::Overflow)),
            Err(UsbError::Stall) => {
                if let Err(e) = self.dev.reset_endpoint(ep) {
                    return Err(self.recover(e));
                }
                0
            }
            Err(e) => return Err(self.recover(e)),
        };

        let mut csw = [0; 13];
        let mut status = self.dev.bulk_in(self.input, &mut csw, TIMEOUT_MS);
        if status == Err(UsbError::Stall) {
            status =
                self.dev.reset_endpoint(self.input).and_then(|()| self.dev.bulk_in(self.input, &mut csw, TIMEOUT_MS));
        }
        match status {
            Ok(13) => {}
            Ok(_) => return Err(self.recover(UsbError::Io)),
            Err(e) => return Err(self.recover(e)),
        }
        let residue = u32::from_le_bytes([csw[8], csw[9], csw[10], csw[11]]);
        if &csw[..4] != b"USBS" || csw[4..8] != self.tag.to_le_bytes() || residue > len {
            return Err(self.recover(UsbError::Io));
        }
        match csw[12] {
            0 => Ok(transferred.min((len - residue) as usize)),
            1 => Err(Error::CommandFailed),
            _ => Err(self.recover(UsbError::Io)),
        }
    }
}
