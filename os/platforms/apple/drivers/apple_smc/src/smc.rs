//! The SMC request/reply protocol, typed helpers and notifications.

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use makepad_os_core::drv::Clock;
use makepad_os_core::hal::HalError;
use makepad_os_core::safe_hw::{drain_bounded, poll_bounded};

use crate::key::{self, KeyInfo, SmcKey, SmcType, SmcValue};

/// Request types (bits 7:0).
pub const SMC_READ_KEY: u64 = 0x10;
pub const SMC_WRITE_KEY: u64 = 0x11;
pub const SMC_GET_KEY_BY_INDEX: u64 = 0x12;
pub const SMC_GET_KEY_INFO: u64 = 0x13;
pub const SMC_INITIALIZE: u64 = 0x17;
pub const SMC_NOTIFICATION: u64 = 0x18;
/// Request id bits 15:12: replies carry it back.
pub const MSG_ID_SHIFT: u32 = 12;
pub const MSG_ID_MASK: u64 = 0xf;
/// Request size bits 23:16 (bytes to read or write).
pub const MSG_SIZE_SHIFT: u32 = 16;
/// Key or index bits 63:32.
pub const MSG_KEY_SHIFT: u32 = 32;
/// Reply: result bits 7:0 (0 = success), id 15:12, size 31:16, value 63:32 (reads of <= 4 bytes).
pub const RESULT_SUCCESS: u8 = 0;
pub const RESULT_KEY_NOT_FOUND: u8 = 0x84;
/// Notification events (bits 63:32): event class in the high half, argument in the low half.
pub const EVENT_POWER_BUTTON: u16 = 0x7201;
pub const EVENT_LID: u16 = 0x7203;

/// Longest a single request may wait for its reply.
pub const REPLY_TIMEOUT_NS: u64 = 10_000_000;
const POLL_NS: u64 = 10_000;
// Retain the latest reply window of notifications even when the client
// only reads telemetry. Report an overrun when it resumes consuming events.
const EVENT_BUDGET: usize = (REPLY_TIMEOUT_NS / POLL_NS) as usize;
/// The largest value a key holds (the shared buffer holds at least this much).
pub const MAX_VALUE_LEN: usize = 255;

/// The SMC endpoint (0x20 of its RTKit coprocessor) and its shared buffer.
pub trait SmcLink {
    /// Sends one 64-bit request.
    fn send(&mut self, msg: u64) -> Result<(), HalError>;
    /// The next 64-bit message from the SMC, if one arrived.
    fn recv(&mut self) -> Option<u64>;
    /// Maps the shared buffer the SMC named in its INITIALIZE reply.
    fn map_shmem(&mut self, addr: u64) -> Result<(), HalError>;
    fn shmem_read(&self, off: usize, dst: &mut [u8]);
    fn shmem_write(&mut self, off: usize, src: &[u8]);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmcError {
    Link(HalError),
    Timeout,
    NotInitialized,
    KeyNotFound(SmcKey),
    /// Any other non-zero result code.
    Failed { key: SmcKey, result: u8 },
    /// Fan control belongs to the SMC alone: this driver never writes a fan key.
    FanControl(SmcKey),
    /// The value is larger than the shared buffer allows, or not the expected size.
    BadSize,
    /// The key's type is not the one the helper decodes.
    BadType(SmcType),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmcEvent {
    Overflow { lost: usize },
    PowerButton { pressed: bool },
    Lid { closed: bool },
    /// Any other notification: the whole 64-bit message as it arrived.
    Other(u64),
}

impl SmcEvent {
    /// Decodes a notification message. A known class with an argument other than 0 or 1 is
    /// kept as `Other`, so nothing the SMC says is reinterpreted or lost.
    pub const fn decode(msg: u64) -> Self {
        let event = (msg >> 32) as u32;
        match ((event >> 16) as u16, event as u16) {
            (EVENT_POWER_BUTTON, arg @ 0..=1) => SmcEvent::PowerButton { pressed: arg == 1 },
            (EVENT_LID, arg @ 0..=1) => SmcEvent::Lid { closed: arg == 1 },
            _ => SmcEvent::Other(msg),
        }
    }
}

const fn request(cmd: u64, id: u8, size: u8, key_or_index: u32) -> u64 {
    cmd | (id as u64 & MSG_ID_MASK) << MSG_ID_SHIFT | (size as u64) << MSG_SIZE_SHIFT | (key_or_index as u64) << MSG_KEY_SHIFT
}

/// The `F` family: fan mode (`F0Md`), target (`F0Tg`), limits, and the global force and test
/// switches. The SMC cools the machine by itself, and an override would outlive this kernel.
const fn is_fan_key(key: SmcKey) -> bool {
    key.bytes()[0] == b'F'
}
const _: () = assert!(is_fan_key(SmcKey::new(b"F0Md")) && is_fan_key(SmcKey::new(b"F0Tg")) && !is_fan_key(key::SYSTEM_EVENT));

pub struct Smc<L: SmcLink, C: Clock> {
    link: L,
    clock: C,
    next_id: u8,
    shmem: Option<u64>,
    sensor_info: Vec<(SmcKey, KeyInfo)>,
    events: VecDeque<SmcEvent>,
    lost_events: usize,
}

impl<L: SmcLink, C: Clock> Smc<L, C> {
    pub fn new(link: L, clock: C) -> Self {
        Self { link, clock, next_id: 0, shmem: None, sensor_info: Vec::new(), events: VecDeque::new(), lost_events: 0 }
    }

    pub fn link(&self) -> &L {
        &self.link
    }
    pub fn link_mut(&mut self) -> &mut L {
        &mut self.link
    }
    pub fn shmem_addr(&self) -> Option<u64> {
        self.shmem
    }

    /// Sends INITIALIZE; the reply is the shared buffer's address, which the link maps.
    pub fn init(&mut self) -> Result<u64, SmcError> {
        self.sensor_info.clear();
        let addr = self.transact(SMC_INITIALIZE, 0, 0)?;
        if addr == 0 {
            return Err(SmcError::Link(HalError::InvalidArg));
        }
        self.link.map_shmem(addr).map_err(SmcError::Link)?;
        self.shmem = Some(addr);
        Ok(addr)
    }

    /// INITIALIZE returns a raw address. Other requests match a reply ID.
    /// Notifications and late replies consume the same deadline as empty polls.
    fn transact(&mut self, cmd: u64, size: u8, arg: u32) -> Result<u64, SmcError> {
        let start = self.clock.now_ns();
        let id = self.next_id;
        self.next_id = (self.next_id + 1) & MSG_ID_MASK as u8;
        self.link.send(request(cmd, id, size, arg)).map_err(SmcError::Link)?;
        let remaining = REPLY_TIMEOUT_NS.saturating_sub(self.clock.now_ns().wrapping_sub(start));
        poll_bounded(
            || self.clock.now_ns(), remaining, remaining.div_ceil(POLL_NS) as u32,
            || {
                let Some(msg) = self.link.recv() else { return Ok(None) };
                if msg & 0xff == SMC_NOTIFICATION {
                    if self.events.len() >= EVENT_BUDGET || self.events.try_reserve(1).is_err() {
                        self.lost_events = self.lost_events.saturating_add(1);
                        if self.events.pop_front().is_none() {
                            return Ok(None);
                        }
                    }
                    self.events.push_back(SmcEvent::decode(msg));
                    return Ok(None);
                }
                if cmd != SMC_INITIALIZE && ((msg >> MSG_ID_SHIFT) & MSG_ID_MASK) as u8 != id {
                    return Ok(None);
                }
                Ok(Some(msg))
            },
            || self.clock.wait(POLL_NS),
        ).map_err(|_| SmcError::Timeout)
    }

    /// Sends a request and waits for the reply with its id; returns (size, value).
    fn call(&mut self, cmd: u64, size: u8, arg: u32, key: SmcKey) -> Result<(u16, u32), SmcError> {
        if self.shmem.is_none() {
            return Err(SmcError::NotInitialized);
        }
        let reply = self.transact(cmd, size, arg)?;
        match reply as u8 {
            RESULT_SUCCESS => Ok(((reply >> 16) as u16, (reply >> 32) as u32)),
            RESULT_KEY_NOT_FOUND => Err(SmcError::KeyNotFound(key)),
            result => Err(SmcError::Failed { key, result }),
        }
    }

    /// Reads `key` into `buf` (its size is the size asked for); returns the size the SMC gave.
    pub fn read_key(&mut self, key: SmcKey, buf: &mut [u8]) -> Result<usize, SmcError> {
        if buf.is_empty() || buf.len() > MAX_VALUE_LEN {
            return Err(SmcError::BadSize);
        }
        let (size, value) = self.call(SMC_READ_KEY, buf.len() as u8, key.0, key)?;
        let size = usize::from(size).min(buf.len());
        if buf.len() <= 4 {
            buf.copy_from_slice(&value.to_le_bytes()[..buf.len()]);
        } else {
            self.link.shmem_read(0, &mut buf[..size]);
        }
        Ok(size)
    }

    /// Writes `data` to `key` through the shared buffer. The only sender of `SMC_WRITE_KEY`.
    /// Refuses every fan key before anything reaches the SMC.
    pub fn write_key(&mut self, key: SmcKey, data: &[u8]) -> Result<(), SmcError> {
        if is_fan_key(key) {
            return Err(SmcError::FanControl(key));
        }
        if data.is_empty() || data.len() > MAX_VALUE_LEN {
            return Err(SmcError::BadSize);
        }
        if self.shmem.is_none() {
            return Err(SmcError::NotInitialized);
        }
        self.link.shmem_write(0, data);
        self.call(SMC_WRITE_KEY, data.len() as u8, key.0, key).map(|_| ())
    }

    pub fn key_info(&mut self, key: SmcKey) -> Result<KeyInfo, SmcError> {
        self.call(SMC_GET_KEY_INFO, 0, key.0, key)?;
        let mut b = [0u8; KeyInfo::LEN];
        self.link.shmem_read(0, &mut b);
        Ok(KeyInfo::decode(&b))
    }

    /// The key at position `index` of the SMC's sorted key table.
    pub fn key_by_index(&mut self, index: u32) -> Result<SmcKey, SmcError> {
        let (_, value) = self.call(SMC_GET_KEY_BY_INDEX, 0, index, SmcKey(index))?;
        // The key comes back in wire (little-endian) order of its four characters.
        Ok(SmcKey(value.swap_bytes()))
    }

    pub fn key_count(&mut self) -> Result<u32, SmcError> {
        let mut b = [0u8; 4];
        self.read_key(key::KEY_COUNT, &mut b)?;
        // `#KEY` is big-endian `ui32` on Apple Silicon SMC (e.g. M4 returns `[0x00, 0x00, 0x04, 0x48]` = 1096).
        Ok(u32::from_be_bytes(b))
    }

    /// Every key whose name starts with `prefix`. Cost: one request per key of the SMC.
    pub fn keys_with_prefix(&mut self, prefix: &[u8; 2]) -> Result<Vec<SmcKey>, SmcError> {
        let n = self.key_count()?;
        let mut out = Vec::new();
        for i in 0..n {
            let k = self.key_by_index(i)?;
            if k.starts_with(prefix) {
                out.push(k);
            }
        }
        Ok(out)
    }

    /// Reads and decodes `key` by its own type.
    pub fn read_value(&mut self, key: SmcKey) -> Result<(SmcType, SmcValue), SmcError> {
        let info = self.key_info(key)?;
        Ok((info.ty, self.read_typed(key, info)?))
    }

    fn read_typed(&mut self, key: SmcKey, info: KeyInfo) -> Result<SmcValue, SmcError> {
        let mut buf = [0u8; MAX_VALUE_LEN];
        let n = self.read_key(key, &mut buf[..usize::from(info.size)])?;
        Ok(SmcValue::decode(info.ty, &buf[..n]))
    }

    /// A whole number, decoded by the type and width the SMC reports for `key` right now.
    /// `None` when the key is absent, refused or holds no usable number; an error only when the
    /// SMC itself does not answer.
    pub fn read_quantity(&mut self, key: SmcKey) -> Result<Option<u64>, SmcError> {
        self.read_described(key, KeyInfo::quantity)
    }

    /// A yes/no key of any width; `None` and errors as for [`Self::read_quantity`].
    pub fn read_flag(&mut self, key: SmcKey) -> Result<Option<bool>, SmcError> {
        self.read_described(key, KeyInfo::is_set)
    }

    fn read_described<T>(&mut self, key: SmcKey, decode: fn(&KeyInfo, &[u8]) -> Option<T>) -> Result<Option<T>, SmcError> {
        let mut buf = [0u8; MAX_VALUE_LEN];
        let read = self.key_info(key).and_then(|info| {
            let n = self.read_key(key, &mut buf[..usize::from(info.size)])?;
            Ok(decode(&info, &buf[..n]))
        });
        match read {
            Err(e @ (SmcError::Link(_) | SmcError::Timeout | SmcError::NotInitialized)) => Err(e),
            read => Ok(read.unwrap_or(None)),
        }
    }

    /// A numeric key in thousandths of its unit.
    pub fn read_milli(&mut self, key: SmcKey) -> Result<i64, SmcError> {
        // Only reuse read-only temperature and tachometer descriptors from this
        // initialized key table. Power and control keys always probe their width.
        let slot = self.sensor_info.iter().position(|&(k, _)| k == key);
        let info = match slot {
            Some(i) => self.sensor_info[i].1,
            None => self.key_info(key)?,
        };
        let result = self.read_typed(key, info)
            .and_then(|v| v.milli(info.ty).ok_or(SmcError::BadType(info.ty)));
        match (slot, result) {
            (Some(i), Err(_)) => {
                // Rediscover on the next sample. Never retry a timed-out request here.
                self.sensor_info.swap_remove(i);
            }
            (None, Ok(_)) if matches!(key.bytes(), [b'T', b'p' | b'g', ..] | [b'F', b'0'..=b'9', b'A', b'c'])
                && info.flags & (KeyInfo::FLAG_READABLE | KeyInfo::FLAG_WRITABLE) == KeyInfo::FLAG_READABLE
                && self.sensor_info.try_reserve(1).is_ok() => self.sensor_info.push((key, info)),
            _ => {}
        }
        result
    }

    /// All CPU (`Tp*`) or GPU (`Tg*`) temperatures in m°C.
    pub fn temperatures(&mut self, prefix: &[u8; 2]) -> Result<Vec<(SmcKey, i64)>, SmcError> {
        let keys = self.keys_with_prefix(prefix)?;
        let mut out = Vec::with_capacity(keys.len());
        for k in keys {
            out.push((k, self.read_milli(k)?));
        }
        Ok(out)
    }

    pub fn fan_count(&mut self) -> Result<u8, SmcError> {
        let mut b = [0u8; 1];
        self.read_key(key::FAN_COUNT, &mut b)?;
        Ok(b[0])
    }

    /// Fan `n`'s actual speed (`F<n>Ac`) in RPM.
    pub fn fan_rpm(&mut self, n: u8) -> Result<u32, SmcError> {
        let k = SmcKey::with_digit(b"F0Ac", 1, n).ok_or(SmcError::BadSize)?;
        Ok((self.read_milli(k)? / 1000) as u32)
    }

    /// Fan `n`'s target speed (`F<n>Tg`) in RPM.
    pub fn fan_target_rpm(&mut self, n: u8) -> Result<u32, SmcError> {
        let k = SmcKey::with_digit(b"F0Tg", 1, n).ok_or(SmcError::BadSize)?;
        Ok((self.read_milli(k)? / 1000) as u32)
    }

    /// Battery voltage (`B0AV`) in mV; `None` when the SMC has no plausible reading.
    pub fn battery_millivolts(&mut self) -> Result<Option<u32>, SmcError> {
        // A battery that powers or accompanies a running machine is never at 0 mV.
        Ok(self.read_quantity(key::BATTERY_VOLTAGE)?.and_then(|mv| u32::try_from(mv).ok()).filter(|&mv| mv != 0))
    }

    /// Charging inhibited (`CH0C` non-zero, at whatever width this firmware gives it).
    pub fn charging_inhibited(&mut self) -> Result<Option<bool>, SmcError> {
        self.read_flag(key::CHARGE_CONTROL)
    }

    /// The SMC's record of the last shutdown's cause (`MSSD`), for the boot log.
    pub fn last_shutdown_cause(&mut self) -> Result<i8, SmcError> {
        let mut b = [0u8; 1];
        self.read_key(key::SHUTDOWN_CAUSE, &mut b)?;
        Ok(b[0] as i8)
    }

    /// Powers the machine off: `MBSE` = "offw". Returns only if the SMC refused.
    pub fn power_off(&mut self) -> Result<(), SmcError> {
        self.write_key(key::SYSTEM_EVENT, &key::CMD_POWER_OFF.to_le_bytes())
    }

    /// Restarts the machine: `MBSE` = "rest".
    pub fn restart(&mut self) -> Result<(), SmcError> {
        self.write_key(key::SYSTEM_EVENT, &key::CMD_RESTART.to_le_bytes())
    }

    /// Return a queued notification or skip at most one ID cycle of stale replies.
    pub fn next_event(&mut self) -> Option<SmcEvent> {
        if self.lost_events != 0 {
            return Some(SmcEvent::Overflow { lost: core::mem::take(&mut self.lost_events) });
        }
        if let Some(event) = self.events.pop_front() {
            return Some(event);
        }
        let mut event = None;
        drain_bounded(MSG_ID_MASK as usize + 1, || {
            let msg = self.link.recv()?;
            if msg & 0xff == SMC_NOTIFICATION {
                event = Some(SmcEvent::decode(msg));
                return None;
            }
            Some(())
        }, |_| {});
        event
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::battery::{ChargeStatus, PowerReading, PowerSource};
    use alloc::collections::BTreeMap;
    use alloc::vec;
    use core::cell::Cell;

    #[derive(Default)]
    struct FakeClock {
        now: Cell<u64>,
    }

    impl Clock for FakeClock {
        fn now_ns(&self) -> u64 {
            self.now.get()
        }
        fn wait(&self, ns: u64) {
            self.now.set(self.now.get() + ns.max(1));
        }
    }

    const SHMEM: u64 = 0x2_1000_0000;

    /// A mock SMC: a sorted key table, a shared buffer, and replies queued as requests arrive.
    #[derive(Default)]
    struct MockSmc {
        keys: BTreeMap<SmcKey, (SmcType, Vec<u8>, u8)>,
        shmem: Vec<u8>,
        mapped: Option<u64>,
        out: VecDeque<u64>,
        commands: Vec<u64>,
        writes: Vec<(SmcKey, Vec<u8>)>,
        silent: bool,
        /// Caps the size a read replies with.
        short: Option<usize>,
        replay: Option<u64>,
    }

    impl MockSmc {
        fn with_keys() -> Self {
            let mut m = MockSmc { shmem: vec![0; 0x4000], ..Default::default() };
            let rw = KeyInfo::FLAG_READABLE | KeyInfo::FLAG_WRITABLE;
            m.put(b"Tp01", SmcType::Flt, &52.5f32.to_le_bytes(), KeyInfo::FLAG_READABLE);
            m.put(b"Tp05", SmcType::Flt, &61.25f32.to_le_bytes(), KeyInfo::FLAG_READABLE);
            m.put(b"Tg0f", SmcType::Sp78, &((45 << 8) | 128u16).to_le_bytes(), KeyInfo::FLAG_READABLE);
            m.put(b"TB0T", SmcType::Flt, &30.0f32.to_le_bytes(), KeyInfo::FLAG_READABLE);
            m.put(b"FNum", SmcType::Ui8, &[2], KeyInfo::FLAG_READABLE);
            m.put(b"F0Ac", SmcType::Flt, &1834.7f32.to_le_bytes(), KeyInfo::FLAG_READABLE);
            m.put(b"F1Ac", SmcType::Flt, &2101.0f32.to_le_bytes(), KeyInfo::FLAG_READABLE);
            m.put(b"F0Tg", SmcType::Flt, &1800.0f32.to_le_bytes(), rw);
            m.put(b"B0AV", SmcType::Ui16, &12_612u16.to_le_bytes(), KeyInfo::FLAG_READABLE);
            m.put(b"CH0C", SmcType::Ui8, &[0], rw);
            m.put(b"MSSD", SmcType::Si8, &[0xfd], KeyInfo::FLAG_READABLE);
            m.put(b"MBSE", SmcType::Ch8, b"\0\0\0\0", KeyInfo::FLAG_WRITABLE);
            m.put(b"RPlt", SmcType::Raw8, b"J314sMac", KeyInfo::FLAG_READABLE);
            let n = m.keys.len() as u32 + 1;
            m.put(b"#KEY", SmcType::Ui32, &n.to_be_bytes(), KeyInfo::FLAG_READABLE);
            m
        }
        fn put(&mut self, k: &[u8; 4], ty: SmcType, v: &[u8], flags: u8) {
            self.keys.insert(SmcKey::new(k), (ty, v.to_vec(), flags));
        }
        fn reply(&mut self, id: u64, result: u8, size: u16, value: u32) {
            self.out.push_back(u64::from(result) | id << MSG_ID_SHIFT | u64::from(size) << 16 | u64::from(value) << 32);
        }
        fn notify(&mut self, event: u32) {
            self.out.push_back(SMC_NOTIFICATION | u64::from(event) << 32);
        }
    }

    /// `SmcType::Raw8` stands for a type code this driver does not decode.
    #[allow(non_upper_case_globals)]
    impl SmcType {
        const Raw8: SmcType = SmcType::Other(u32::from_be_bytes(*b"ch8*") ^ 0x2020_2020);
    }

    impl SmcLink for MockSmc {
        fn send(&mut self, msg: u64) -> Result<(), HalError> {
            self.commands.push(msg & 0xff);
            if self.silent {
                return Ok(());
            }
            let (cmd, id, size, arg) = (msg & 0xff, (msg >> MSG_ID_SHIFT) & MSG_ID_MASK, (msg >> 16) as u8, (msg >> 32) as u32);
            match cmd {
                SMC_INITIALIZE => self.out.push_back(SHMEM),
                SMC_READ_KEY => match self.keys.get(&SmcKey(arg)).cloned() {
                    Some((_, v, _)) => {
                        let n = v.len().min(usize::from(size)).min(self.short.unwrap_or(usize::MAX));
                        let mut small = [0u8; 4];
                        if n <= 4 {
                            small[..n].copy_from_slice(&v[..n]);
                        } else {
                            self.shmem[..n].copy_from_slice(&v[..n]);
                        }
                        self.reply(id, 0, n as u16, u32::from_le_bytes(small));
                    }
                    None => self.reply(id, RESULT_KEY_NOT_FOUND, 0, 0),
                },
                SMC_WRITE_KEY => {
                    let data = self.shmem[..usize::from(size)].to_vec();
                    match self.keys.get_mut(&SmcKey(arg)) {
                        Some(entry) if entry.2 & KeyInfo::FLAG_WRITABLE != 0 => {
                            entry.1 = data.clone();
                            self.writes.push((SmcKey(arg), data));
                            self.reply(id, 0, 0, 0);
                        }
                        Some(_) => self.reply(id, 0x86, 0, 0),
                        None => self.reply(id, RESULT_KEY_NOT_FOUND, 0, 0),
                    }
                }
                SMC_GET_KEY_INFO => match self.keys.get(&SmcKey(arg)).cloned() {
                    Some((ty, v, flags)) => {
                        let info = KeyInfo { size: v.len() as u8, ty, flags };
                        self.shmem[..6].copy_from_slice(&info.encode());
                        self.reply(id, 0, 6, 0);
                    }
                    None => self.reply(id, RESULT_KEY_NOT_FOUND, 0, 0),
                },
                SMC_GET_KEY_BY_INDEX => match self.keys.keys().nth(arg as usize) {
                    Some(k) => {
                        let wire = k.0.swap_bytes();
                        self.reply(id, 0, 4, wire);
                    }
                    None => self.reply(id, RESULT_KEY_NOT_FOUND, 0, 0),
                },
                _ => self.reply(id, 0x81, 0, 0),
            }
            Ok(())
        }
        fn recv(&mut self) -> Option<u64> {
            self.out.pop_front().or(self.replay)
        }
        fn map_shmem(&mut self, addr: u64) -> Result<(), HalError> {
            self.mapped = Some(addr);
            Ok(())
        }
        fn shmem_read(&self, off: usize, dst: &mut [u8]) {
            dst.copy_from_slice(&self.shmem[off..off + dst.len()]);
        }
        fn shmem_write(&mut self, off: usize, src: &[u8]) {
            self.shmem[off..off + src.len()].copy_from_slice(src);
        }
    }

    fn smc() -> Smc<MockSmc, FakeClock> {
        let mut smc = Smc::new(MockSmc::with_keys(), FakeClock::default());
        assert_eq!(smc.init(), Ok(SHMEM));
        smc
    }

    #[test]
    fn smc_zero_mmio_and_flood_bounded_test() {
        let mut gated = Smc::new(MockSmc { silent: true, replay: Some(0), ..Default::default() }, FakeClock::default());
        assert_eq!(gated.init(), Err(SmcError::Link(HalError::InvalidArg)));
        assert_eq!(gated.link().mapped, None);
        assert_eq!(gated.next_event(), None);
        let mut smc = smc();
        smc.link.silent = true;
        smc.link.replay = Some(0); // ID 0 is stale after INITIALIZE.
        assert_eq!(smc.key_count(), Err(SmcError::Timeout));
        let start = smc.clock.now_ns();
        assert!(start > 0 && start < 20_000_000);
        smc.link.replay = Some(SMC_NOTIFICATION);
        assert_eq!(smc.key_count(), Err(SmcError::Timeout));
        assert!(smc.clock.now_ns() - start < 20_000_000);
        assert_eq!(smc.events.len(), EVENT_BUDGET);
        assert_eq!(smc.key_count(), Err(SmcError::Timeout));
        assert_eq!(smc.events.len(), EVENT_BUDGET);
        smc.link.silent = false;
        assert_eq!(smc.key_count(), Ok(14), "an event overrun must not wedge telemetry");
        assert_eq!(smc.next_event(), Some(SmcEvent::Overflow { lost: EVENT_BUDGET }));
        assert_eq!(smc.next_event(), Some(SmcEvent::Other(SMC_NOTIFICATION)));
    }

    #[test]
    fn fourcc_packing_and_type_codes() {
        let k = SmcKey::new(b"F0Ac");
        assert_eq!(k.0, 0x4630_4163, "'F' lands in bits 31:24");
        assert_eq!(&k.bytes(), b"F0Ac");
        assert_eq!(SmcKey::with_digit(b"F0Tg", 1, 3), Some(SmcKey::new(b"F3Tg")));
        assert_eq!(SmcKey::with_digit(b"F0Tg", 1, 10), None, "one decimal digit only");
        assert!(SmcKey::new(b"Tp0D").starts_with(b"Tp") && !SmcKey::new(b"TB0T").starts_with(b"Tp"));
        assert_eq!(request(SMC_READ_KEY, 3, 4, k.0), 0x4630_4163_0004_3010, "key 63:32, size 23:16, id 15:12, type 7:0");
        for ty in [SmcType::Flt, SmcType::Ui8, SmcType::Ui16, SmcType::Ui32, SmcType::Si8, SmcType::Si16, SmcType::Flag, SmcType::Sp78, SmcType::Ioft, SmcType::Ch8] {
            assert_eq!(SmcType::from_code(ty.code()), ty, "{ty:?} round-trips");
        }
        let info = KeyInfo { size: 4, ty: SmcType::Flt, flags: KeyInfo::FLAG_READABLE };
        assert_eq!(&info.encode(), b"\x04flt \x80");
        assert_eq!(KeyInfo::decode(&info.encode()), info);
    }

    #[test]
    fn value_decoding() {
        assert_eq!(SmcValue::decode(SmcType::Flt, &52.5f32.to_le_bytes()).milli(SmcType::Flt), Some(52_500));
        assert_eq!(SmcValue::decode(SmcType::Sp78, &0xff80u16.to_le_bytes()), SmcValue::Signed(-128), "sp78 is signed");
        assert_eq!(SmcValue::decode(SmcType::Sp78, &0x2d80u16.to_le_bytes()).milli(SmcType::Sp78), Some(45_500), "sp78 45.5 °C");
        assert_eq!(SmcValue::decode(SmcType::Ioft, &(3i64 << 16 | 0x8000).to_le_bytes()).milli(SmcType::Ioft), Some(3_500), "ioft 48.16");
        assert_eq!(SmcValue::decode(SmcType::Si16, &(-5i16).to_le_bytes()), SmcValue::Signed(-5));
        assert_eq!(SmcValue::decode(SmcType::Ui32, &0x0102_0304u32.to_le_bytes()), SmcValue::Unsigned(0x0102_0304), "little-endian");
        assert_eq!(SmcValue::decode(SmcType::Flag, &[1]), SmcValue::Flag(true));
        assert!(matches!(SmcValue::decode(SmcType::Ui16, &[1, 2, 3, 4]), SmcValue::Raw(_, 4)), "a size that does not fit the type stays raw");
        assert_eq!(SmcValue::decode(SmcType::Ch8, b"offw"), SmcValue::Chars(u32::from_be_bytes(*b"offw")));
        assert_eq!(SmcValue::Float(f32::NAN).milli(SmcType::Flt), None, "an all-ones float is no reading");
        assert_eq!(SmcValue::Unsigned(u64::MAX).milli(SmcType::Ui64), None);

        let info = |ty, size| KeyInfo { size, ty, flags: KeyInfo::FLAG_READABLE };
        assert_eq!(info(SmcType::Ui8, 1).quantity(&[5]), info(SmcType::Ui32, 4).quantity(&[5, 0, 0, 0]));
        assert_eq!(info(SmcType::Flt, 4).quantity(&46.9f32.to_le_bytes()), Some(46));
        assert_eq!(info(SmcType::Sp78, 2).quantity(&0x2d80u16.to_le_bytes()), Some(45));
        assert_eq!(info(SmcType::Si16, 2).quantity(&(-5i16).to_le_bytes()), None);
        assert_eq!(info(SmcType::Ui32, 4).quantity(&[5]), None, "a short read");
        assert_eq!(info(SmcType::Ui32, 4).is_set(&[0, 0, 0, 1]), Some(true), "either byte order");
        assert_eq!(info(SmcType::Ch8, 1).is_set(&[0]), Some(false));
        assert_eq!(info(SmcType::Ui8, 1).is_set(&[0xff]), None);
        assert_eq!(info(SmcType::Ui8, 2).is_set(&[1, 0]), None, "a size that contradicts the type");
        assert_eq!(info(SmcType::Other(0), 0).quantity(&[]), None);
    }

    #[test]
    fn key_read_write_info_and_enumeration() {
        let mut smc = smc();
        assert_eq!(smc.link().mapped, Some(SHMEM), "the shared buffer from INITIALIZE was mapped");

        let mut b = [0u8; 4];
        assert_eq!(smc.read_key(SmcKey::new(b"F0Tg"), &mut b), Ok(4));
        assert_eq!(f32::from_le_bytes(b), 1800.0, "a 4-byte read comes back in the reply");
        let mut long = [0u8; 8];
        assert_eq!(smc.read_key(SmcKey::new(b"RPlt"), &mut long), Ok(8));
        assert_eq!(&long, b"J314sMac", "a longer read comes through the shared buffer");
        assert_eq!(smc.read_key(SmcKey::new(b"Zzzz"), &mut b), Err(SmcError::KeyNotFound(SmcKey::new(b"Zzzz"))));

        assert_eq!(smc.key_info(SmcKey::new(b"B0AV")), Ok(KeyInfo { size: 2, ty: SmcType::Ui16, flags: KeyInfo::FLAG_READABLE }));
        smc.write_key(SmcKey::new(b"CH0C"), &[1]).unwrap();
        assert_eq!(smc.charging_inhibited(), Ok(Some(true)), "a write is read back");
        assert_eq!(smc.write_key(SmcKey::new(b"B0AV"), &[0, 0]), Err(SmcError::Failed { key: SmcKey::new(b"B0AV"), result: 0x86 }), "a read-only key refuses writes");

        let n = smc.key_count().unwrap();
        assert_eq!(n, 14);
        assert_eq!(smc.key_by_index(0), Ok(SmcKey::new(b"#KEY")), "the table is sorted by key");
        let all: Vec<SmcKey> = (0..n).map(|i| smc.key_by_index(i).unwrap()).collect();
        assert!(all.windows(2).all(|w| w[0] < w[1]), "enumeration walks the sorted table");
        assert_eq!(smc.key_by_index(n), Err(SmcError::KeyNotFound(SmcKey(n))));

        let mut fresh = Smc::new(MockSmc::with_keys(), FakeClock::default());
        assert_eq!(fresh.read_key(SmcKey::new(b"FNum"), &mut [0u8; 1]), Err(SmcError::NotInitialized));
    }

    #[test]
    fn fan_control_is_never_written() {
        let mut smc = smc();
        smc.link.commands.clear();
        let shmem = smc.link.shmem.clone();
        let fans = (0..=9u8).flat_map(|n| [b"F0Md", b"F0Tg", b"F0Mn", b"F0Mx"].map(|k| SmcKey::with_digit(k, 1, n).unwrap()));
        for key in fans.chain([SmcKey::new(b"FS! "), SmcKey::new(b"Ftst"), key::FAN_COUNT]) {
            assert_eq!(smc.write_key(key, &[1]), Err(SmcError::FanControl(key)));
        }
        assert!(smc.link.commands.is_empty() && smc.link.writes.is_empty(), "nothing was sent");
        assert_eq!(smc.link.shmem, shmem, "nor staged");
        assert_eq!(smc.fan_target_rpm(0), Ok(1800), "reading a fan key stays allowed");
        smc.restart().unwrap();
        assert_eq!(smc.link.writes.len(), 1);
    }

    #[test]
    fn thermal_fan_and_battery_helpers() {
        let mut smc = smc();
        assert_eq!(smc.temperatures(b"Tp"), Ok(vec![(SmcKey::new(b"Tp01"), 52_500), (SmcKey::new(b"Tp05"), 61_250)]), "CPU sensors in m°C");
        assert_eq!(smc.temperatures(b"Tg"), Ok(vec![(SmcKey::new(b"Tg0f"), 45_500)]), "GPU sensor in sp78");
        assert_eq!(smc.fan_count(), Ok(2));
        assert_eq!(smc.fan_rpm(0), Ok(1834));
        assert_eq!(smc.fan_rpm(1), Ok(2101));
        assert_eq!(smc.fan_rpm(2), Err(SmcError::KeyNotFound(SmcKey::new(b"F2Ac"))), "no third fan");
        assert_eq!(smc.battery_millivolts(), Ok(Some(12_612)));
        assert_eq!(smc.charging_inhibited(), Ok(Some(false)));
        smc.link.put(b"CH0C", SmcType::Ui32, &1u32.to_le_bytes(), KeyInfo::FLAG_READABLE);
        assert_eq!(smc.charging_inhibited(), Ok(Some(true)), "a wider key decodes too");
        assert_eq!(smc.read_milli(SmcKey::new(b"RPlt")), Err(SmcError::BadType(SmcType::Raw8)), "a non-numeric key has no numeric value");
    }

    #[test]
    fn telemetry_reuses_descriptors_and_reads_live_values() {
        let mut smc = smc();
        for key in [b"Tp02", b"Tp03", b"Tg01"] {
            smc.link.put(key, SmcType::Flt, &40.0f32.to_le_bytes(), KeyInfo::FLAG_READABLE);
        }
        let sample = |s: &mut Smc<MockSmc, FakeClock>| {
            let temps = [b"Tp01", b"Tp02", b"Tp03", b"Tp05", b"Tg01", b"Tg0f"]
                .map(|k| s.read_milli(SmcKey::new(k)).unwrap());
            (temps, s.fan_rpm(0).unwrap())
        };
        smc.link.commands.clear();
        assert_eq!(sample(&mut smc), ([52_500, 40_000, 40_000, 61_250, 40_000, 45_500], 1834));
        assert_eq!(smc.link.commands, [SMC_GET_KEY_INFO, SMC_READ_KEY].repeat(7));

        smc.link.commands.clear();
        smc.link.put(b"Tp01", SmcType::Flt, &55.25f32.to_le_bytes(), KeyInfo::FLAG_READABLE);
        smc.link.put(b"F0Ac", SmcType::Flt, &1999.0f32.to_le_bytes(), KeyInfo::FLAG_READABLE);
        smc.link.notify(u32::from(EVENT_LID) << 16 | 1);
        assert_eq!(sample(&mut smc), ([55_250, 40_000, 40_000, 61_250, 40_000, 45_500], 1999));
        assert_eq!(smc.link.commands, [SMC_READ_KEY; 7]);
        assert_eq!(smc.next_event(), Some(SmcEvent::Lid { closed: true }));
        assert!(smc.link.writes.is_empty());
    }

    #[test]
    fn telemetry_rediscovers_after_error_and_reinitialization() {
        let mut smc = smc();
        let key = SmcKey::new(b"Tp01");
        assert_eq!(smc.read_milli(key), Ok(52_500));
        smc.link.commands.clear();
        smc.link.put(b"Tp01", SmcType::Sp78, &0x2d80u16.to_le_bytes(), KeyInfo::FLAG_READABLE);
        assert_eq!(smc.read_milli(key), Err(SmcError::BadType(SmcType::Flt)));
        assert_eq!(smc.read_milli(key), Ok(45_500));
        assert_eq!(smc.link.commands, [SMC_READ_KEY, SMC_GET_KEY_INFO, SMC_READ_KEY]);

        smc.link.commands.clear();
        smc.link.silent = true;
        assert_eq!(smc.read_milli(key), Err(SmcError::Timeout));
        assert_eq!(smc.link.commands, [SMC_READ_KEY]);
        smc.link.silent = false;
        assert_eq!(smc.read_milli(key), Ok(45_500));
        assert_eq!(smc.link.commands, [SMC_READ_KEY, SMC_GET_KEY_INFO, SMC_READ_KEY]);

        smc.link.commands.clear();
        smc.link.put(b"Tp01", SmcType::Flt, &37.0f32.to_le_bytes(), KeyInfo::FLAG_READABLE);
        assert_eq!(smc.init(), Ok(SHMEM));
        assert_eq!(smc.read_milli(key), Ok(37_000));
        assert_eq!(smc.link.commands, [SMC_INITIALIZE, SMC_GET_KEY_INFO, SMC_READ_KEY]);
    }

    #[test]
    fn controls_and_writable_sensors_always_probe() {
        let mut smc = smc();
        let rw = KeyInfo::FLAG_READABLE | KeyInfo::FLAG_WRITABLE;
        smc.link.put(b"Tp01", SmcType::Flt, &52.5f32.to_le_bytes(), rw);
        smc.link.commands.clear();
        for _ in 0..2 {
            assert_eq!(smc.read_milli(SmcKey::new(b"Tp01")), Ok(52_500));
            assert_eq!(smc.fan_target_rpm(0), Ok(1800));
            assert_eq!(smc.read_milli(key::BATTERY_VOLTAGE), Ok(12_612_000));
        }
        assert_eq!(smc.link.commands, [SMC_GET_KEY_INFO, SMC_READ_KEY].repeat(6));
    }

    #[test]
    fn power_off_restart_and_notifications() {
        let mut smc = smc();
        smc.link.notify(u32::from(EVENT_POWER_BUTTON) << 16 | 1);
        assert_eq!(smc.last_shutdown_cause(), Ok(-3), "MSSD is read; the queued notification waits");
        assert_eq!(smc.next_event(), Some(SmcEvent::PowerButton { pressed: true }), "a notification during a request is kept");
        smc.link.notify(u32::from(EVENT_LID) << 16 | 1);
        smc.link.notify(u32::from(EVENT_POWER_BUTTON) << 16);
        smc.link.notify(0x1234_5678);
        assert_eq!(smc.next_event(), Some(SmcEvent::Lid { closed: true }));
        assert_eq!(smc.next_event(), Some(SmcEvent::PowerButton { pressed: false }));
        assert_eq!(smc.next_event(), Some(SmcEvent::Other(0x1234_5678_0000_0018)));
        assert_eq!(smc.next_event(), None);

        smc.power_off().unwrap();
        smc.restart().unwrap();
        let mbse = SmcKey::new(b"MBSE");
        let writes: Vec<_> = smc.link().writes.iter().filter(|w| w.0 == mbse).map(|w| w.1.clone()).collect();
        assert_eq!(writes, [b"wffo".to_vec(), b"tser".to_vec()], "MBSE gets 'offw' then 'rest', little-endian on the wire");

        let mut dead = Smc::new(MockSmc::with_keys(), FakeClock::default());
        dead.link.silent = true;
        assert_eq!(dead.init(), Err(SmcError::Timeout), "a silent SMC times out");
    }

    /// A laptop on battery with every documented power key at its documented width.
    fn laptop() -> Smc<MockSmc, FakeClock> {
        let mut smc = smc();
        let ro = KeyInfo::FLAG_READABLE;
        smc.link.put(b"BUIC", SmcType::Ui8, &[47], ro);
        smc.link.put(b"BSFC", SmcType::Flag, &[0], ro);
        smc.link.put(b"B0TE", SmcType::Ui16, &312u16.to_le_bytes(), ro);
        smc.link.put(b"B0TF", SmcType::Ui16, &[0xff; 2], ro);
        smc.link.put(b"CHIS", SmcType::Ui32, &[0; 4], ro);
        smc.link.put(b"AC-n", SmcType::Ui16, &20_000u16.to_le_bytes(), ro);
        smc.link.put(b"AC-i", SmcType::Ui16, &4_700u16.to_le_bytes(), ro);
        smc.link.put(b"ACPW", SmcType::Ui32, &94_000u32.to_le_bytes(), ro);
        smc.link.put(b"CHNC", SmcType::Ui64, &(1u64 << 7 | 1 << 40).to_le_bytes(), ro);
        smc
    }

    #[test]
    fn power_reading_decodes_by_key_info() {
        let mut smc = laptop();
        let mut expected = PowerReading {
            source: Some(PowerSource::Battery),
            adapter_mv: Some(20_000),
            adapter_ma: Some(4_700),
            adapter_mw: Some(94_000),
            battery_mv: Some(12_612),
            percent: Some(47),
            full: Some(false),
            minutes_to_empty: Some(312),
            minutes_to_full: None,
            charge_status: Some(ChargeStatus(1 << 7 | 1 << 40)),
        };
        assert_eq!(smc.read_power(), Ok(expected));
        assert!(expected.charge_status.unwrap().charger_absent() && !expected.charge_status.unwrap().battery_full());

        // The same fields after a firmware update changed their widths under the same names.
        smc.link.put(b"BUIC", SmcType::Ui32, &47u32.to_le_bytes(), KeyInfo::FLAG_READABLE);
        smc.link.put(b"B0TE", SmcType::Ui32, &312u32.to_le_bytes(), KeyInfo::FLAG_READABLE);
        smc.link.put(b"CHIS", SmcType::Ui8, &[1], KeyInfo::FLAG_READABLE);
        expected.source = Some(PowerSource::External);
        assert_eq!(smc.read_power(), Ok(expected), "widths are probed on every read");
        assert!(smc.link.writes.is_empty() && !smc.link.commands.contains(&SMC_WRITE_KEY), "observation never writes");
    }

    #[test]
    fn unusable_power_values_are_unavailable() {
        let names = [b"BUIC", b"BSFC", b"B0TE", b"B0TF", b"CHIS", b"AC-n", b"AC-i", b"ACPW", b"CHNC", b"B0AV"];
        for (ty, len) in [(SmcType::Ui8, 1), (SmcType::Ui16, 2), (SmcType::Ui32, 4), (SmcType::Ui64, 8), (SmcType::Flt, 4), (SmcType::Flag, 1), (SmcType::Raw8, 4)] {
            let mut smc = smc();
            for name in names {
                smc.link.put(name, ty, &[0xffu8; 8][..len], KeyInfo::FLAG_READABLE);
            }
            assert_eq!(smc.read_power(), Ok(PowerReading::default()), "all ones as {ty:?}");
        }
        let mut smc = laptop();
        smc.link.put(b"B0TE", SmcType::Ui32, &0xffffu32.to_le_bytes(), KeyInfo::FLAG_READABLE);
        smc.link.put(b"BUIC", SmcType::Ui8, &[101], KeyInfo::FLAG_READABLE);
        smc.link.put(b"B0AV", SmcType::Ui16, &[0; 2], KeyInfo::FLAG_READABLE);
        let r = smc.read_power().unwrap();
        assert_eq!((r.minutes_to_empty, r.percent, r.battery_mv), (None, None, None), "0xffff in a wide key, 101 %, 0 mV");

        let mut smc = laptop();
        smc.link.short = Some(0);
        assert_eq!(smc.read_power(), Ok(PowerReading::default()), "empty replies");
        smc.link.short = Some(1);
        let r = smc.read_power().unwrap();
        assert_eq!((r.percent, r.minutes_to_empty, r.source, r.charge_status), (Some(47), None, None, None), "one byte of a wider key is no value");
    }

    #[test]
    fn absent_keys_are_no_battery_and_a_dead_smc_is_an_error() {
        let mut desktop = smc();
        desktop.link.keys.remove(&key::BATTERY_VOLTAGE);
        assert_eq!(desktop.read_power(), Ok(PowerReading::default()));

        let mut smc = laptop();
        smc.link.silent = true;
        smc.link.commands.clear();
        assert_eq!(smc.read_power(), Err(SmcError::Timeout));
        assert_eq!(smc.link.commands.len(), 1, "stops at the first timeout");
        let mut fresh = Smc::new(MockSmc::with_keys(), FakeClock::default());
        assert_eq!(fresh.read_power(), Err(SmcError::NotInitialized));
    }

    #[test]
    fn unknown_notifications_keep_every_bit() {
        for msg in [0x7203_0002_0000_0018, 0x7201_0100_0000_0018, 0xffff_ffff_ffff_ff18, 0x7206_0001_00ab_cd18, 0x18] {
            assert_eq!(SmcEvent::decode(msg), SmcEvent::Other(msg));
        }
        let mut smc = smc();
        smc.link.out.push_back(0x7206_0001_00ab_cd18);
        assert_eq!(smc.fan_count(), Ok(2), "a notification is not taken for the reply");
        assert_eq!(smc.next_event(), Some(SmcEvent::Other(0x7206_0001_00ab_cd18)));
        smc.link.notify(u32::from(EVENT_LID) << 16 | 1);
        smc.link.notify(u32::from(EVENT_LID) << 16);
        assert_eq!(smc.next_event(), Some(SmcEvent::Lid { closed: true }));
        assert_eq!(smc.next_event(), Some(SmcEvent::Lid { closed: false }));
    }

    #[test]
    fn key_count_decodes_big_endian_m4_wire_bytes() {
        let mut mock = MockSmc::with_keys();
        // Live M4 (t8132) SMC returns `#KEY` as big-endian `ui32` (`[0x00, 0x00, 0x04, 0x48]` = 1096).
        mock.put(b"#KEY", SmcType::Ui32, &[0x00, 0x00, 0x04, 0x48], KeyInfo::FLAG_READABLE);
        let mut smc = Smc::new(mock, FakeClock::default());
        smc.init().unwrap();
        assert_eq!(smc.key_count(), Ok(1096));
    }
}
