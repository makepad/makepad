//! SCSI commands carried in BOT CBWs. Multi-byte CDB and response fields are big-endian.
use crate::bot::{Bot, Data, Error as BotError};
use makepad_os_core::{hal::HalError, safe_hw::UsbDeviceCap};

#[derive(Debug)]
pub(crate) enum Error {
    Hal(HalError),
    Sense { key: u8, asc: u8 },
}

impl From<Error> for HalError {
    fn from(e: Error) -> Self {
        match e {
            Error::Hal(e) => e,
            Error::Sense { key: 7, .. } => HalError::Unsupported, // DATA PROTECT
            Error::Sense { .. } => HalError::Io,
        }
    }
}

impl<D: UsbDeviceCap> Bot<D> {
    fn scsi(&mut self, cdb: &[u8], data: Data<'_>) -> Result<usize, Error> {
        match self.command(cdb, data) {
            Ok(n) => Ok(n),
            Err(BotError::Transport(e)) => Err(Error::Hal(e.into_hal_error())),
            Err(BotError::CommandFailed) => {
                let mut sense = [0; 18];
                let n = self.command(&[3, 0, 0, 0, 18, 0], Data::In(&mut sense)).map_err(|e| match e {
                    BotError::Transport(e) => Error::Hal(e.into_hal_error()),
                    BotError::CommandFailed => Error::Hal(HalError::Io),
                })?;
                let (key, asc) = match sense[0] & 0x7f {
                    0x70 | 0x71 if n >= 3 => (sense[2] & 15, if n >= 13 && sense[7] >= 5 { sense[12] } else { 0 }),
                    0x72 | 0x73 if n >= 4 => (sense[1] & 15, sense[2]),
                    _ => return Err(Error::Hal(HalError::Io)),
                };
                Err(Error::Sense { key, asc })
            }
        }
    }

    pub fn probe_disk(&mut self) -> Result<(u64, u32, bool), HalError> {
        let mut inquiry = [0; 36];
        if self.scsi(&[0x12, 0, 0, 0, 36, 0], Data::In(&mut inquiry))? < 5 {
            return Err(HalError::Io);
        }
        if inquiry[0] != 0 {
            // connected direct-access block device
            return Err(HalError::Unsupported);
        }
        for attempt in 0..=5 {
            match self.scsi(&[0; 6], Data::None) {
                Ok(_) => break,
                Err(Error::Sense { key: 6, .. } | Error::Sense { key: 2, asc: 4 }) if attempt < 5 => continue,
                Err(e) => return Err(e.into()),
            }
        }

        let mut mode = [0; 4];
        // Request just the mode parameter header. If MODE SENSE is optional on
        // this device and unavailable, we can still safely expose it read-only.
        let protected = match self.scsi(&[0x1a, 8, 0x3f, 0, 4, 0], Data::In(&mut mode)) {
            Ok(4) if mode[0] >= 3 => mode[2] & 0x80 != 0,
            Err(Error::Sense { key: 5, .. }) => true,
            Ok(_) => return Err(HalError::Io),
            Err(e) => return Err(e.into()),
        };
        let mut capacity = [0; 8];
        if self.scsi(&[0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0], Data::In(&mut capacity))? != 8 {
            return Err(HalError::Io);
        }
        let last = u32::from_be_bytes([capacity[0], capacity[1], capacity[2], capacity[3]]);
        let (last, sector) = if last == u32::MAX {
            let mut cdb = [0; 16];
            cdb[..2].copy_from_slice(&[0x9e, 0x10]);
            cdb[13] = 32;
            let mut large = [0; 32];
            if self.scsi(&cdb, Data::In(&mut large))? < 12 {
                return Err(HalError::Io);
            }
            (
                u64::from_be_bytes(core::array::from_fn(|i| large[i])),
                u32::from_be_bytes(core::array::from_fn(|i| large[8 + i])),
            )
        } else {
            (u64::from(last), u32::from_be_bytes(core::array::from_fn(|i| capacity[4 + i])))
        };
        if !sector.is_power_of_two() || !(512..=4096).contains(&sector) {
            return Err(HalError::Unsupported);
        }
        Ok((last.checked_add(1).ok_or(HalError::Unsupported)?, sector, protected))
    }

    pub fn transfer(&mut self, lba: u64, sectors: u32, mut data: Data<'_>) -> Result<(), HalError> {
        let write = matches!(data, Data::Out(_));
        let mut cdb = [0; 16];
        // The entire command must be addressable, including a chunk straddling 2^32.
        let len = if lba + u64::from(sectors - 1) <= u64::from(u32::MAX) {
            cdb[0] = if write { 0x2a } else { 0x28 };
            cdb[2..6].copy_from_slice(&(lba as u32).to_be_bytes());
            cdb[7..9].copy_from_slice(&(sectors as u16).to_be_bytes());
            10
        } else {
            cdb[0] = if write { 0x8a } else { 0x88 };
            cdb[2..10].copy_from_slice(&lba.to_be_bytes());
            cdb[10..14].copy_from_slice(&sectors.to_be_bytes());
            16
        };
        let expected = data.len();
        let cdb = &cdb[..len];
        let transferred = match self.scsi(cdb, data.reborrow()) {
            Err(Error::Sense { key: 6, .. }) => self.scsi(cdb, data),
            result => result,
        }?;
        if transferred != expected {
            return Err(HalError::Io);
        }
        Ok(())
    }

    pub fn flush_disk(&mut self) -> Result<(), HalError> {
        match self.scsi(&[0x35, 0, 0, 0, 0, 0, 0, 0, 0, 0], Data::None) {
            Ok(_) | Err(Error::Sense { key: 5, .. }) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}
