//! One half-duplex servo bus: requests, replies and the rules that keep it safe.

use crate::packet::{self, Frame, Item, Scan, Status, HEADER, MAX_ID, MAX_PACKET};
use crate::{fast_sync, xl330, DxlError, IdSet};

/// The serial line. The board implements it.
pub trait HalfDuplexSerial {
    type Error;
    /// Sends every byte. Returns once the last one has left and the line is free for the reply.
    fn write_all(&mut self, bytes: &[u8]) -> Result<(), Self::Error>;
    /// The next received byte, or `None` after `timeout_us` without one.
    fn read_byte_timeout(&mut self, timeout_us: u32) -> Result<Option<u8>, Self::Error>;
    /// Drops everything received so far.
    fn flush_rx(&mut self) -> Result<(), Self::Error>;
    /// The time now, by the clock that the caller of the bus goes by. `None` if the line has none.
    fn now_us(&self) -> Option<u64> {
        None
    }
}

/// States that every device on the bus was shown to ignore a Sync Write that does not list it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyncWriteAllowed(());

impl SyncWriteAllowed {
    /// Call only after that check on this very set of devices, torque off.
    pub fn after_bench_check() -> Self {
        Self(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BusPolicy {
    /// Unknown devices share the bus. Every write names one device.
    #[default]
    SharedBusConservative,
    VerifiedSyncWriteSafe(SyncWriteAllowed),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncReadKind {
    /// 0x82: one status packet per device. Every device supports it.
    Separate,
    /// 0x8a: one joined reply. Fails for all later devices if one does not support it.
    Fast,
}

#[derive(Clone, Copy, Debug)]
pub struct BusConfig {
    pub policy: BusPolicy,
    /// The receiver hears what the host sends. Checks those bytes and drops them.
    pub strip_tx_echo: bool,
    /// Longest wait for a device to begin its reply. Covers its Return Delay Time.
    pub reply_timeout_us: u32,
    /// Longest gap inside a reply.
    pub byte_timeout_us: u32,
    /// Hardware Error Status bits that keep no servo from its goals, such as
    /// [`xl330::SUPPLY_ERROR`] on a supply that is known to be above the servos' own limit.
    pub benign_errors: u8,
}

impl Default for BusConfig {
    fn default() -> Self {
        Self { policy: BusPolicy::default(), strip_tx_echo: false, reply_timeout_us: 3000, byte_timeout_us: 500, benign_errors: 0 }
    }
}

/// What an emergency stop achieved, by servo.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StopSummary {
    pub requested: IdSet,
    /// Not device IDs. Nothing was sent to them.
    pub rejected: IdSet,
    /// Torque Enable was read back as 0.
    pub confirmed_off: IdSet,
    /// Torque Enable last read back as on.
    pub still_on: IdSet,
    /// At least one write was not sent, was refused or was not acknowledged.
    pub write_faults: IdSet,
    /// At least one read-back failed.
    pub read_faults: IdSet,
}

impl StopSummary {
    /// Every servo asked for is known to be off.
    pub fn all_off(&self) -> bool {
        !self.requested.is_empty() && self.rejected.is_empty() && self.confirmed_off == self.requested
    }
}

/// How often an emergency stop tries a servo that is not yet known to be off.
const STOP_PASSES: usize = 3;
/// Bytes accepted while waiting for one reply, so that a babbling line cannot hold the caller.
const RX_BUDGET: usize = 4 * MAX_PACKET;
/// What a read fault costs of that budget: it may have taken a whole timeout, not just a byte.
const READ_FAULT_COST: usize = RX_BUDGET / 32;

/// A bus lent out for reads alone, to whoever wants another device on it than the servos.
pub struct BusReader<'a, S>(&'a mut DxlBus<S>);

impl<S: HalfDuplexSerial> BusReader<'_, S> {
    pub fn read(&mut self, id: u8, addr: u16, out: &mut [u8]) -> Result<Status, DxlError> {
        self.0.read(id, addr, out)
    }
}

pub struct DxlBus<S> {
    pub(crate) serial: S,
    pub config: BusConfig,
    /// Servos whose Drive Mode was seen to keep torque off on a goal write.
    goal_safe: IdSet,
    /// A late reply may still be on its way. Only a quiet line clears this.
    dirty_rx: bool,
    tx: [u8; MAX_PACKET],
    rx: [u8; MAX_PACKET],
    rx_start: usize,
    rx_end: usize,
    rx_budget: usize,
    crc_failed: bool,
}

impl<S: HalfDuplexSerial> DxlBus<S> {
    pub fn new(serial: S, config: BusConfig) -> Self {
        Self {
            serial,
            config,
            goal_safe: IdSet::default(),
            dirty_rx: true,
            tx: [0; MAX_PACKET],
            rx: [0; MAX_PACKET],
            rx_start: 0,
            rx_end: 0,
            rx_budget: 0,
            crc_failed: false,
        }
    }

    /// The serial line, for example to change its baud rate or to replace it. What was proven about
    /// the devices may not hold for the line that comes back, so this withdraws every goal check,
    /// the Sync Write policy and the benign errors.
    pub fn serial_mut(&mut self) -> &mut S {
        self.goal_safe = IdSet::default();
        self.config.policy = BusPolicy::SharedBusConservative;
        self.config.benign_errors = 0;
        self.dirty_rx = true;
        &mut self.serial
    }

    pub fn reader(&mut self) -> BusReader<'_, S> {
        BusReader(self)
    }

    /// The line's time once no late reply is awaited any more, so that the next request leaves
    /// right after it. `None` if the line has no clock.
    pub fn settled_at_us(&mut self) -> Result<Option<u64>, DxlError> {
        self.settle()?;
        Ok(self.serial.now_us())
    }

    /// The device's model number, firmware version and status.
    pub fn ping(&mut self, id: u8) -> Result<(u16, u8, Status), DxlError> {
        packet::check_device_id(id)?;
        let len = packet::encode_ping(&mut self.tx, id)?;
        self.transmit(len)?;
        let item = self.reply(id, 3)?;
        match *item.data {
            [low, high, firmware] => Ok((u16::from_le_bytes([low, high]), firmware, item.status)),
            _ => Err(DxlError::UnexpectedReply),
        }
    }

    pub fn read(&mut self, id: u8, addr: u16, out: &mut [u8]) -> Result<Status, DxlError> {
        if packet::max_status_packet(out.len()) > MAX_PACKET {
            return Err(DxlError::BufferTooSmall);
        }
        let len = packet::encode_read(&mut self.tx, id, addr, out.len())?;
        self.transmit(len)?;
        let item = self.reply(id, out.len())?;
        out.copy_from_slice(item.data);
        Ok(item.status)
    }

    /// Whether a servo that reports a hardware error has none but benign ones. It is asked only if
    /// there are such.
    pub fn is_benign_alert(&mut self, id: u8) -> Result<bool, DxlError> {
        if self.config.benign_errors == 0 {
            return Ok(false);
        }
        let mut errors = [0];
        self.read(id, xl330::HARDWARE_ERROR, &mut errors)?;
        Ok(errors[0] & !self.config.benign_errors == 0)
    }

    /// Writes to one device and checks its reply. A write that can reach a goal is refused until
    /// [`Self::prepare_goal_safe`] has passed for that servo.
    pub fn write(&mut self, id: u8, addr: u16, data: &[u8]) -> Result<Status, DxlError> {
        let len = packet::encode_write(&mut self.tx, id, addr, data)?;
        self.check_goal_write(addr, data.len(), &[id])?;
        self.forget_if_changed(addr, data.len());
        self.transmit(len)?;
        Ok(self.reply(id, 0)?.status)
    }

    pub fn reboot(&mut self, id: u8) -> Result<Status, DxlError> {
        let len = packet::encode_reboot(&mut self.tx, id)?;
        self.goal_safe.remove(id);
        self.transmit(len)?;
        Ok(self.reply(id, 0)?.status)
    }

    pub fn set_torque(&mut self, id: u8, on: bool) -> Result<Status, DxlError> {
        self.write(id, xl330::TORQUE_ENABLE, &[u8::from(on)])
    }

    /// Allows goal writes to `id` after reading, with torque off, that they cannot turn torque on
    /// and that `id` has no Secondary ID. Fails if a reply carries a hardware alert that is not benign.
    ///
    /// This looks at one servo only. The caller must know that no other device on the bus has `id`
    /// as its Secondary ID: it would obey the same goal, unchecked. Use
    /// [`Self::prepare_fleet_goal_safe`] unless that is certain.
    pub fn prepare_goal_safe(&mut self, id: u8) -> Result<(), DxlError> {
        self.goal_safe.remove(id);
        self.check_goal_safe(id)?;
        self.goal_safe.insert(id);
        Ok(())
    }

    /// Allows goal writes to `ids`, which must be every servo on the bus, once all of them have
    /// passed the check. If one fails, no servo on the bus may be sent a goal.
    pub fn prepare_fleet_goal_safe(&mut self, ids: &[u8]) -> Result<(), DxlError> {
        self.goal_safe = IdSet::default();
        packet::check_id_list(ids)?;
        for &id in ids {
            self.check_goal_safe(id)?;
        }
        for &id in ids {
            self.goal_safe.insert(id);
        }
        Ok(())
    }

    fn check_goal_safe(&mut self, id: u8) -> Result<(), DxlError> {
        let mut torque = [0];
        let known = self.read(id, xl330::TORQUE_ENABLE, &mut torque)?.alert();
        if known && !self.is_benign_alert(id)? {
            return Err(DxlError::HardwareAlert);
        }
        if torque != [0] {
            return Err(DxlError::TorqueEnabled);
        }
        const _: () = assert!(xl330::SECONDARY_ID == xl330::DRIVE_MODE + 2);
        let mut modes = [0; 3];
        let alert = match self.read(id, xl330::DRIVE_MODE, &mut modes) {
            Ok(status) => status.alert(),
            Err(error) if error.has_hardware_alert() => return Err(error),
            Err(_) => return Err(DxlError::TorqueOnByGoalEnabled),
        };
        let [drive_mode, _, secondary_id] = modes;
        if secondary_id <= MAX_ID {
            // It also obeys goals meant for another servo, so no earlier check stands.
            self.goal_safe = IdSet::default();
        }
        if alert && !known && !self.is_benign_alert(id)? {
            return Err(DxlError::HardwareAlert);
        }
        if secondary_id <= MAX_ID {
            return Err(DxlError::SecondaryIdActive(id));
        }
        if drive_mode & xl330::DRIVE_MODE_TORQUE_ON_BY_GOAL != 0 {
            return Err(DxlError::TorqueOnByGoalEnabled);
        }
        Ok(())
    }

    /// Reads `size` bytes at `addr` from every device in `ids`. Calls `on_item` once per ID, in
    /// order, with its position. Returns how many answered.
    ///
    /// An error means that the request itself was refused: nothing was sent and `on_item` was not
    /// called. A fault on the line, such as `EchoMismatch`, comes to `on_item` for each ID it
    /// cost, and the result is then `Ok`, with 0 if nobody was heard.
    pub fn sync_read(
        &mut self,
        kind: SyncReadKind,
        addr: u16,
        size: usize,
        ids: &[u8],
        on_item: &mut dyn FnMut(usize, Result<Item, DxlError>),
    ) -> Result<usize, DxlError> {
        let len = packet::encode_sync_read(&mut self.tx, kind, addr, size, ids)?;
        let preamble = match kind {
            SyncReadKind::Separate if packet::max_status_packet(size) <= MAX_PACKET => None,
            SyncReadKind::Fast if fast_sync::PREAMBLE + ids.len() * fast_sync::block_len(size) <= MAX_PACKET => {
                Some(fast_sync::preamble(ids.len(), size).ok_or(DxlError::BufferTooSmall)?)
            }
            _ => return Err(DxlError::BufferTooSmall),
        };
        let mut good = 0;
        let mut next = 0;
        let mut deliver = |index: usize, item: Result<Item, DxlError>| {
            let item = item.and_then(|item| item.status.check().map(|_| item));
            good += usize::from(item.is_ok());
            on_item(index, item);
        };
        let error = match (self.transmit(len), preamble) {
            (Err(error), _) => error,
            (Ok(()), Some(preamble)) => self.receive_joined(&preamble, size, ids, &mut next, &mut deliver),
            (Ok(()), None) => self.receive_separate(size, ids, &mut next, &mut deliver),
        };
        self.dirty_rx |= next < ids.len();
        for index in next..ids.len() {
            deliver(index, Err(error));
        }
        Ok(good)
    }

    /// Writes `size` bytes at `addr` to every device in `ids`, taken in order from `data`.
    /// Nothing answers: check the effect with the next read.
    pub fn sync_write(&mut self, addr: u16, size: usize, ids: &[u8], data: &[u8]) -> Result<(), DxlError> {
        let BusPolicy::VerifiedSyncWriteSafe(proof) = self.config.policy else {
            return Err(DxlError::SyncWriteForbidden);
        };
        let len = packet::encode_sync_write(&mut self.tx, proof, addr, size, ids, data)?;
        self.check_goal_write(addr, size, ids)?;
        self.forget_if_changed(addr, size);
        self.transmit(len)
    }

    /// Turns torque off on every servo and reads back that it is off. No fault ends it early: all
    /// servos are written before any is read back, and those not known to be off are tried again.
    ///
    /// Writes to one servo at a time, unless Sync Write is verified safe. Never broadcasts Write.
    /// The writes do not wait for a quiet line; only the read-backs do. Every servo needs a new
    /// goal check afterwards.
    pub fn emergency_stop(&mut self, servo_ids: &[u8]) -> StopSummary {
        self.goal_safe = IdSet::default();
        let mut summary = StopSummary::default();
        let mut list = [0u8; MAX_ID as usize + 1];
        let mut count = 0;
        for &id in servo_ids {
            if packet::check_device_id(id).is_err() {
                summary.rejected.insert(id);
            } else if summary.requested.insert(id) {
                list[count] = id;
                count += 1;
            }
        }
        let list = &list[..count];
        let mut synced = IdSet::default();
        if let BusPolicy::VerifiedSyncWriteSafe(proof) = self.config.policy {
            // Nothing answers a Sync Write, so a lost one goes unseen: send it more than once.
            for _ in 0..STOP_PASSES {
                for ids in list.chunks(64) {
                    let off = &[0; 64][..ids.len()];
                    let sent = packet::encode_sync_write(&mut self.tx, proof, xl330::TORQUE_ENABLE, 1, ids, off)
                        .and_then(|len| self.send_stop(len));
                    let outcome = if sent.is_ok() { &mut synced } else { &mut summary.write_faults };
                    for &id in ids {
                        outcome.insert(id);
                    }
                }
            }
        }
        for pass in 0..STOP_PASSES {
            for &id in list {
                if summary.confirmed_off.contains(id) || (pass == 0 && synced.contains(id)) {
                    continue;
                }
                if self.torque_off_now(id).is_err() {
                    summary.write_faults.insert(id);
                }
            }
            for &id in list {
                if summary.confirmed_off.contains(id) {
                    continue;
                }
                let mut torque = [0];
                match self.read(id, xl330::TORQUE_ENABLE, &mut torque) {
                    Ok(_) if torque == [0] => {
                        summary.confirmed_off.insert(id);
                        summary.still_on.remove(id);
                    }
                    Ok(_) => {
                        summary.still_on.insert(id);
                    }
                    Err(_) => {
                        summary.read_faults.insert(id);
                    }
                }
            }
            if summary.confirmed_off == summary.requested {
                break;
            }
        }
        summary
    }

    /// Asks one servo that an emergency stop left unconfirmed once more: turns its torque off and reads
    /// back whether it is. One that does not answer costs a single reply timeout.
    pub fn confirm_torque_off(&mut self, id: u8) -> Result<bool, DxlError> {
        self.goal_safe.remove(id);
        match self.torque_off_now(id) {
            // One that has shut itself down may refuse the write, and has no torque all the same.
            Ok(()) | Err(DxlError::Device { .. }) => {}
            Err(error) => return Err(error),
        }
        let mut torque = [0];
        self.read(id, xl330::TORQUE_ENABLE, &mut torque)?;
        Ok(torque == [0])
    }

    /// Turns torque off even on a line that never falls quiet. The acknowledgement may be a late
    /// one, so only a read-back proves the effect. It is awaited even after a fault: the frame may
    /// have left, and its reply must not collide with the stop of the next servo.
    fn torque_off_now(&mut self, id: u8) -> Result<(), DxlError> {
        let len = packet::encode_write(&mut self.tx, id, xl330::TORQUE_ENABLE, &[0])?;
        let sent = self.send_stop(len);
        if sent.is_err() {
            // An old acknowledgement may still be queued, so the first one proves nothing.
            self.wait_out_reply();
            return sent;
        }
        self.reply(id, 0).map(|_| ())
    }

    /// Drops what arrives until the line has been quiet for a whole reply timeout. Read faults do
    /// not end the wait, and `RX_BUDGET` bounds it.
    fn wait_out_reply(&mut self) {
        let quiet_us = self.config.reply_timeout_us.max(self.config.byte_timeout_us);
        let mut budget = RX_BUDGET;
        while budget > 0 {
            budget = budget.saturating_sub(match self.read_byte(quiet_us) {
                Ok(Some(_)) => 1,
                Ok(None) => return,
                Err(_) => READ_FAULT_COST,
            });
        }
    }

    fn check_goal_write(&self, addr: u16, len: usize, ids: &[u8]) -> Result<(), DxlError> {
        if xl330::may_write_goal(addr, len) && !ids.iter().all(|&id| self.goal_safe.contains(id)) {
            return Err(DxlError::GoalNotPrepared);
        }
        Ok(())
    }

    fn forget_if_changed(&mut self, addr: u16, len: usize) {
        if xl330::may_change_identity(addr, len) {
            self.goal_safe = IdSet::default();
        }
    }

    /// Sends `tx[..len]` once no late reply can be taken for the answer to it.
    fn transmit(&mut self, len: usize) -> Result<(), DxlError> {
        self.settle()?;
        self.send(len)
    }

    fn settle(&mut self) -> Result<(), DxlError> {
        if self.dirty_rx { self.resync() } else { Ok(()) }
    }

    /// Drops what arrives until the line has been quiet for as long as a device may take to reply.
    fn resync(&mut self) -> Result<(), DxlError> {
        let quiet_us = self.config.reply_timeout_us.max(self.config.byte_timeout_us);
        self.serial.flush_rx().map_err(|_| DxlError::Serial)?;
        for _ in 0..RX_BUDGET {
            if self.read_byte(quiet_us)?.is_none() {
                self.dirty_rx = false;
                return Ok(());
            }
        }
        Err(DxlError::BusNoisy)
    }

    /// Sends `tx[..len]` and, on an echoing line, takes the same bytes back.
    fn send(&mut self, len: usize) -> Result<(), DxlError> {
        let result = self.clear_rx().and_then(|()| self.write_and_strip_echo(len));
        self.dirty_rx |= result.is_err();
        result
    }

    /// Like [`Self::send`], but a receiver that cannot be cleared does not hold the frame back. The
    /// fault is returned all the same.
    fn send_stop(&mut self, len: usize) -> Result<(), DxlError> {
        let cleared = self.clear_rx();
        let result = cleared.and(self.write_and_strip_echo(len));
        self.dirty_rx |= result.is_err();
        result
    }

    fn clear_rx(&mut self) -> Result<(), DxlError> {
        self.rx_start = 0;
        self.rx_end = 0;
        self.rx_budget = RX_BUDGET;
        self.crc_failed = false;
        self.serial.flush_rx().map_err(|_| DxlError::Serial)
    }

    fn write_and_strip_echo(&mut self, len: usize) -> Result<(), DxlError> {
        self.serial.write_all(&self.tx[..len]).map_err(|_| DxlError::Serial)?;
        if self.config.strip_tx_echo {
            for i in 0..len {
                if self.read_byte(self.config.byte_timeout_us)? != Some(self.tx[i]) {
                    return Err(DxlError::EchoMismatch);
                }
            }
        }
        Ok(())
    }

    fn read_byte(&mut self, timeout_us: u32) -> Result<Option<u8>, DxlError> {
        let byte = self.serial.read_byte_timeout(timeout_us).map_err(|_| DxlError::Serial);
        self.dirty_rx |= !matches!(byte, Ok(Some(_)));
        byte
    }

    /// The next intact packet of at most `max_packet` bytes.
    fn receive(&mut self, max_packet: usize) -> Result<Frame, DxlError> {
        loop {
            let scan = packet::scan(&mut self.rx[..self.rx_end], self.rx_start, max_packet, &mut self.crc_failed);
            self.dirty_rx |= self.crc_failed || self.rx_budget == 0;
            match scan {
                Scan::Frame(frame) => {
                    self.rx_start = frame.next;
                    return Ok(frame);
                }
                Scan::Incomplete(at) => self.rx_start = at,
            }
            // A stray byte can look like the start of a header, so only a whole one counts.
            let begun = self.rx_end - self.rx_start >= HEADER.len();
            let timeout = if begun { self.config.byte_timeout_us } else { self.config.reply_timeout_us };
            let byte = if self.rx_budget > 0 { self.read_byte(timeout)? } else { None };
            let Some(byte) = byte else {
                let rest = packet::scan_rest(&mut self.rx[..self.rx_end], self.rx_start, max_packet, &mut self.crc_failed);
                self.rx_start = rest.map_or(self.rx_end, |frame| frame.next);
                return rest.ok_or(if self.crc_failed { DxlError::CrcMismatch } else { DxlError::Timeout });
            };
            self.rx_budget -= 1;
            if self.rx_end == MAX_PACKET {
                // `max_packet` is no larger than the buffer, so an unfinished packet leaves room.
                self.rx.copy_within(self.rx_start.., 0);
                self.rx_end -= self.rx_start;
                self.rx_start = 0;
            }
            self.rx[self.rx_end] = byte;
            self.rx_end += 1;
        }
    }

    /// The status reply of `id` with `size` data bytes. Skips an unstripped echo and late replies.
    fn reply(&mut self, id: u8, size: usize) -> Result<Item<'_>, DxlError> {
        let frame = loop {
            let frame = self.receive(packet::max_status_packet(size))?;
            let Some(item) = frame.item(&self.rx) else { continue };
            if item.id == id {
                item.status.check()?;
                if item.data.len() == size {
                    break frame;
                }
            }
            self.dirty_rx = true;
        };
        frame.item(&self.rx).ok_or(DxlError::UnexpectedReply)
    }

    /// Takes the ordered replies to a Sync Read. Returns the fault of the IDs from `next` on.
    fn receive_separate(&mut self, size: usize, ids: &[u8], next: &mut usize, deliver: &mut dyn FnMut(usize, Result<Item, DxlError>)) -> DxlError {
        while *next < ids.len() {
            let frame = match self.receive(packet::max_status_packet(size)) {
                Ok(frame) => frame,
                Err(error) => return error,
            };
            let Some(item) = frame.item(&self.rx) else { continue };
            let Some(skipped) = ids[*next..].iter().position(|&id| id == item.id) else {
                self.dirty_rx = true;
                continue;
            };
            let missed = if self.crc_failed { DxlError::CrcMismatch } else { DxlError::Timeout };
            for index in *next..*next + skipped {
                deliver(index, Err(missed));
            }
            let fits = item.data.len() == size || item.status.check().is_err();
            // A reply of another length answers an earlier request: the real one is still to come.
            self.dirty_rx |= skipped > 0 || !fits;
            deliver(*next + skipped, if fits { Ok(item) } else { Err(DxlError::UnexpectedReply) });
            *next += skipped + 1;
            self.crc_failed = false;
            self.rx_budget = RX_BUDGET;
        }
        DxlError::Timeout
    }

    /// Takes the joined reply to a Fast Sync Read. Returns the fault of the IDs from `next` on.
    fn receive_joined(
        &mut self,
        preamble: &[u8; fast_sync::PREAMBLE],
        size: usize,
        ids: &[u8],
        next: &mut usize,
        deliver: &mut dyn FnMut(usize, Result<Item, DxlError>),
    ) -> DxlError {
        let block = fast_sync::block_len(size);
        let total = preamble.len() + ids.len() * block;
        let mut len = 0;
        // Why the reply ends early. The blocks before that point are still delivered.
        let mut cut = DxlError::Timeout;
        while len < total && self.rx_budget > 0 {
            // Another device takes over at each block, so it gets the time to begin a reply.
            let turn = len < HEADER.len() || (len >= preamble.len() && (len - preamble.len()) % block == 0);
            let timeout = if turn { self.config.reply_timeout_us } else { self.config.byte_timeout_us };
            match self.read_byte(timeout) {
                Ok(Some(byte)) => self.rx[len] = byte,
                Ok(None) => break,
                Err(error) => {
                    cut = error;
                    break;
                }
            }
            len += 1;
            self.rx_budget -= 1;
            // The request fixes the whole preamble. Slide past an echo or noise until it fits.
            while len <= preamble.len() && self.rx[..len] != preamble[..len] {
                self.rx.copy_within(1..len, 0);
                len -= 1;
            }
        }
        let fault = |error| if error == DxlError::Timeout { cut } else { error };
        let blocks = match fast_sync::blocks(&self.rx[..len], ids, size) {
            Ok(blocks) => blocks,
            Err(error) => return fault(error),
        };
        for item in blocks {
            match item {
                Ok(item) => deliver(*next, Ok(item)),
                Err(error) => return fault(error),
            }
            *next += 1;
        }
        DxlError::Timeout
    }
}
