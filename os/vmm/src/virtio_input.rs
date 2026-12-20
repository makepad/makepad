//! VirtIO input (VirtIO 1.2 §5.8). Each event buffer carries one evdev
//! record. The guest can also post status records, including keyboard LEDs.

#![forbid(unsafe_code)]

use crate::guest_mem::GuestMemory;
use crate::snapshot::{save_count, SaveState, SnapError, StateReader};
use crate::virtio_mmio::{config_bytes, reg, ChainWriter, MmioDevice, QueueError, VirtioDevice, VirtioMmio, Virtqueue, QUEUE_MAX_SIZE};
pub use makepad_os_core::abi::{VirtioInputEvent, VIRTIO_ID_INPUT};
use makepad_os_core::touchpad_gesture::{BTN_LEFT, REL_HWHEEL, REL_WHEEL};
use makepad_os_core::virtio::{EV_ABS, EV_KEY, EV_REL, EV_SYN, INPUT_EVENT_LEN};
use std::collections::VecDeque;

const ID_NAME: u8 = 0x01;
const ID_SERIAL: u8 = 0x02;
const ID_DEVIDS: u8 = 0x03;
const PROP_BITS: u8 = 0x10;
const EV_BITS: u8 = 0x11;
const ABS_INFO: u8 = 0x12;
const EV_LED: u16 = 0x11;
const EV_REP: u16 = 0x14;

// Keep one full event ring ready while the guest replenishes buffers.
const PENDING_EVENTS: usize = QUEUE_MAX_SIZE as usize;

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Preset {
    Keyboard = 1,
    Tablet = 2,
    KeyboardTablet = 3,
}

struct Input {
    preset: Preset,
    select: [u8; 2],
    pending: VecDeque<VirtioInputEvent>,
    dropped: u64,
}

/// An MMIO v2 device with writable input configuration selectors.
pub struct VirtioInputDevice {
    mmio: VirtioMmio<Input>,
}

crate::snapshot::state_fields!(VirtioInputDevice { mmio });

impl Default for VirtioInputDevice {
    fn default() -> Self {
        Self::keyboard_tablet()
    }
}

impl VirtioInputDevice {
    pub fn keyboard() -> Self {
        Self::new(Preset::Keyboard)
    }

    pub fn tablet() -> Self {
        Self::new(Preset::Tablet)
    }

    pub fn keyboard_tablet() -> Self {
        Self::new(Preset::KeyboardTablet)
    }

    fn new(preset: Preset) -> Self {
        let input = Input { preset, select: [0; 2], pending: VecDeque::with_capacity(PENDING_EVENTS), dropped: 0 };
        Self { mmio: VirtioMmio::new(input) }
    }

    /// Queue host events without touching guest memory or waiting for the
    /// driver. Call [`MmioDevice::poll`] to deliver them and raise the IRQ.
    pub fn inject_events(&mut self, events: &[VirtioInputEvent]) {
        let input = self.mmio.device_mut();
        let skip = events.len().saturating_sub(PENDING_EVENTS);
        let incoming = &events[skip..];
        let discard = (input.pending.len() + incoming.len()).saturating_sub(PENDING_EVENTS);
        input.pending.drain(..discard);
        input.dropped = input.dropped.saturating_add((skip + discard) as u64);
        input.pending.extend(incoming.iter().copied());
    }

    /// Oldest events discarded on overflow, cumulative across driver resets.
    pub fn dropped_events(&self) -> u64 {
        self.mmio.device().dropped
    }
}

impl MmioDevice for VirtioInputDevice {
    fn mmio_read(&mut self, offset: u64, size: u8) -> u64 {
        self.mmio.mmio_read(offset, size)
    }

    fn mmio_write(&mut self, offset: u64, size: u8, value: u64, mem: &mut GuestMemory) -> bool {
        if offset >= reg::CONFIG {
            // Only select and subsel are writable, together or bytewise.
            if offset < reg::CONFIG + 2 && matches!(size, 1 | 2 | 4 | 8) {
                let at = (offset - reg::CONFIG) as usize;
                let n = usize::from(size).min(2 - at);
                self.mmio.device_mut().select[at..at + n].copy_from_slice(&value.to_le_bytes()[..n]);
            }
            return false;
        }
        if offset == reg::QUEUE_NOTIFY && value >= 2 {
            return false;
        }
        self.mmio.mmio_write(offset, size, value, mem)
    }

    fn poll(&mut self, mem: &mut GuestMemory) -> bool {
        self.mmio.poll(mem)
    }

    fn irq_pending(&self) -> bool {
        self.mmio.irq_pending()
    }
}

impl SaveState for Input {
    fn save(&self, out: &mut Vec<u8>) -> Result<(), SnapError> {
        (self.preset as u8).save(out)?;
        self.select.save(out)?;
        self.dropped.save(out)?;
        save_count(out, self.pending.len())?;
        for event in &self.pending {
            out.extend_from_slice(&event.to_le_bytes());
        }
        Ok(())
    }

    fn load(&mut self, r: &mut StateReader<'_>) -> Result<(), SnapError> {
        self.preset = match r.read::<u8>()? {
            1 => Preset::Keyboard,
            2 => Preset::Tablet,
            3 => Preset::KeyboardTablet,
            _ => return Err(SnapError::Invalid),
        };
        self.select.load(r)?;
        self.dropped.load(r)?;
        self.pending.clear();
        for _ in 0..r.count(PENDING_EVENTS)? {
            self.pending.push_back(VirtioInputEvent::from_le_bytes(r.read()?));
        }
        Ok(())
    }
}

impl Input {
    fn config_payload(&self, out: &mut [u8]) -> usize {
        let keyboard = self.preset != Preset::Tablet;
        let tablet = self.preset != Preset::Keyboard;
        match (self.select[0], u16::from(self.select[1])) {
            (ID_NAME | ID_SERIAL, 0) => {
                let (name, serial): (&[u8], &[u8]) = match self.preset {
                    Preset::Keyboard => (b"MakepadOS keyboard", b"keyboard"),
                    Preset::Tablet => (b"MakepadOS tablet", b"tablet"),
                    Preset::KeyboardTablet => (b"MakepadOS keyboard and tablet", b"keyboard-tablet"),
                };
                let bytes = if self.select[0] == ID_NAME { name } else { serial };
                out[..bytes.len()].copy_from_slice(bytes);
                bytes.len()
            }
            (ID_DEVIDS, 0) => {
                // BUS_VIRTUAL, vendor, product, version.
                out[..2].copy_from_slice(&6u16.to_le_bytes());
                out[4] = self.preset as u8;
                out[6] = 1;
                8
            }
            (PROP_BITS, 0) if tablet => {
                out[0] = 1; // INPUT_PROP_POINTER
                1
            }
            (EV_BITS, EV_SYN) => {
                out[0] = 1; // SYN_REPORT
                1
            }
            (EV_BITS, EV_KEY) => {
                if keyboard {
                    out[0] = 0xfe; // keyboard codes 1..=255
                    out[1..32].fill(0xff);
                }
                if tablet {
                    let buttons = usize::from(BTN_LEFT) / 8;
                    out[buttons] = 0x1f; // BTN_LEFT through BTN_EXTRA
                    buttons + 1
                } else {
                    32
                }
            }
            (EV_BITS, EV_LED) if keyboard => {
                out[0] = 7; // Num, Caps and Scroll Lock
                1
            }
            (EV_BITS, EV_REP) if keyboard => {
                out[0] = 3; // REP_DELAY and REP_PERIOD
                1
            }
            (EV_BITS, EV_REL) if tablet => {
                for code in [REL_HWHEEL, REL_WHEEL] {
                    out[usize::from(code) / 8] |= 1 << (code % 8);
                }
                2
            }
            (EV_BITS, EV_ABS) if tablet => {
                out[0] = 3; // ABS_X and ABS_Y
                1
            }
            (ABS_INFO, 0 | 1) if tablet => {
                // min, max, fuzz, flat and resolution in device units.
                out[4..8].copy_from_slice(&32767u32.to_le_bytes());
                20
            }
            _ => 0,
        }
    }
}

impl VirtioDevice for Input {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_INPUT
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_count(&self) -> usize {
        2
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        let mut config = [0u8; 8 + 128];
        config[..2].copy_from_slice(&self.select);
        config[2] = self.config_payload(&mut config[8..]) as u8;
        config_bytes(&config, offset, data);
    }

    fn process(&mut self, queues: &mut [Virtqueue], mem: &mut GuestMemory) -> Result<bool, QueueError> {
        for q in queues.iter().filter(|q| q.ready) {
            crate::validate_ring(q, mem)?;
        }
        let [events, status] = queues else { return Err(QueueError::BadChain) };
        let mut used = false;
        // Bound each pass even if the driver keeps refilling both rings.
        for _ in 0..events.size {
            let Some(event) = self.pending.front() else { break };
            let Some(chain) = events.pop(mem)? else { break };
            if !chain.readable.is_empty() || crate::validate_chain(&chain, mem)? < INPUT_EVENT_LEN as u64 {
                return Err(QueueError::BadChain);
            }
            let mut writer = ChainWriter::new(&chain.writable);
            writer.write(mem, &event.to_le_bytes())?;
            events.push_used(mem, chain.head, writer.written())?;
            self.pending.pop_front();
            used = true;
        }
        for _ in 0..status.size {
            let Some(chain) = status.pop(mem)? else { break };
            if !chain.writable.is_empty() || crate::validate_chain(&chain, mem)? < INPUT_EVENT_LEN as u64 {
                return Err(QueueError::BadChain);
            }
            // No physical LEDs to update.
            status.push_used(mem, chain.head, 0)?;
            used = true;
        }
        Ok(used)
    }

    fn reset(&mut self) {
        self.select = [0; 2];
        self.pending.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtio_mmio::{status, test_driver::{bring_up, notify, QSIZE}, INT_CONFIG, INT_USED};

    fn memory() -> GuestMemory {
        let mut mem = GuestMemory::new();
        mem.add_slot(0, Box::new(vec![0u8; 0x10000])).unwrap();
        mem
    }

    fn config(dev: &mut VirtioInputDevice, select: u8, subsel: u16) -> Vec<u8> {
        let mut mem = GuestMemory::new();
        dev.mmio_write(reg::CONFIG, 1, u64::from(select), &mut mem);
        dev.mmio_write(reg::CONFIG + 1, 1, u64::from(subsel), &mut mem);
        let n = dev.mmio_read(reg::CONFIG + 2, 1);
        assert!(n <= 128);
        (0..n).map(|i| dev.mmio_read(reg::CONFIG + 8 + i, 1) as u8).collect()
    }

    #[test]
    fn input_presets_advertise_keys_buttons_wheel_and_absolute_axes() {
        let mut keyboard = VirtioInputDevice::keyboard();
        assert_eq!(keyboard.mmio_read(reg::VERSION, 4), 2);
        assert_eq!(keyboard.mmio_read(reg::DEVICE_ID, 4), 18);
        assert_eq!(config(&mut keyboard, ID_NAME, 0), b"MakepadOS keyboard");
        assert_eq!(config(&mut keyboard, ID_SERIAL, 0), b"keyboard");
        assert_eq!(config(&mut keyboard, ID_DEVIDS, 0), [6, 0, 0, 0, 1, 0, 1, 0]);
        assert_eq!(config(&mut keyboard, EV_BITS, EV_SYN), [1]);
        assert_eq!(config(&mut keyboard, EV_BITS, EV_REP), [3]);
        assert_eq!(config(&mut keyboard, EV_BITS, EV_LED), [7]);
        let keys = config(&mut keyboard, EV_BITS, EV_KEY);
        assert_eq!(keys.len(), 32);
        assert_ne!(keys[30 / 8] & (1 << (30 % 8)), 0);
        assert!(config(&mut keyboard, EV_BITS, EV_ABS).is_empty());
        assert!(config(&mut keyboard, ABS_INFO, 0).is_empty());

        let mut tablet = VirtioInputDevice::tablet();
        assert_eq!(config(&mut tablet, PROP_BITS, 0), [1]);
        assert_eq!(config(&mut tablet, EV_BITS, EV_SYN), [1]);
        assert_eq!(config(&mut tablet, EV_BITS, EV_REL), [64, 1]);
        assert_eq!(config(&mut tablet, EV_BITS, EV_ABS), [3]);
        let buttons = config(&mut tablet, EV_BITS, EV_KEY);
        assert_eq!(buttons[0], 0);
        assert_eq!(buttons[0x110 / 8], 31);
        let mut info = [0u8; 20];
        info[4..8].copy_from_slice(&32767u32.to_le_bytes());
        for axis in 0..=1 {
            assert_eq!(config(&mut tablet, ABS_INFO, axis), info);
        }
        assert!(config(&mut tablet, ABS_INFO, 2).is_empty());
        assert!(config(&mut tablet, EV_BITS, 255).is_empty());
        assert!(config(&mut tablet, 255, 255).is_empty());
        assert_eq!(tablet.mmio_read(u64::MAX, 8), 0);
        tablet.mmio_write(reg::CONFIG, 4, 0xffff_0112, &mut memory());
        assert_eq!(tablet.mmio_read(reg::CONFIG, 4), 0x0014_0112);
        assert_eq!(tablet.mmio_read(reg::CONFIG + 12, 4), 32767);
    }

    #[test]
    fn input_delivers_one_record_per_chain_and_drains_status_without_input() {
        let mut dev = VirtioInputDevice::default();
        let keys = config(&mut dev, EV_BITS, EV_KEY);
        assert_ne!(keys[30 / 8] & (1 << (30 % 8)), 0);
        assert_eq!(keys[0x110 / 8], 31);
        assert_eq!(config(&mut dev, EV_BITS, EV_ABS), [3]);
        let mut mem = memory();
        let mut queues = bring_up(&mut dev, &mut mem, 2, 0x1000);
        let events = [
            VirtioInputEvent::new(EV_KEY, 30, 1),
            VirtioInputEvent::new(EV_ABS, 1, 32767),
            VirtioInputEvent::new(EV_REL, REL_WHEEL, -1),
            VirtioInputEvent::new(EV_SYN, 0, 0),
        ];
        dev.inject_events(&events);
        assert!(!dev.poll(&mut mem));
        for i in 0..events.len() as u64 {
            let gpa = 0x9000 + i * 8;
            queues[0].push(&mut mem, &[(gpa, 3, true), (gpa + 3, 5, true)]);
        }
        assert!(notify(&mut dev, &mut mem, 0));
        for (i, event) in events.iter().enumerate() {
            assert_eq!(queues[0].pop_used(&mem), Some((2 * i as u16, 8)));
            assert_eq!(mem.slice(0x9000 + i as u64 * 8, 8).unwrap(), event.to_le_bytes());
        }
        assert_eq!(queues[0].pop_used(&mem), None);
        assert_eq!(dev.mmio_read(reg::INTERRUPT_STATUS, 4), u64::from(INT_USED));
        dev.mmio_write(reg::INTERRUPT_ACK, 4, u64::from(INT_USED), &mut mem);
        assert!(!dev.irq_pending());

        mem.write_bytes(0xa000, &VirtioInputEvent::new(EV_LED, 1, 1).to_le_bytes()).unwrap();
        let head = queues[1].push(&mut mem, &[(0xa000, 8, false)]);
        assert!(notify(&mut dev, &mut mem, 1));
        assert_eq!(queues[1].pop_used(&mem), Some((head, 0)));
        assert!(dev.irq_pending());
        assert!(!dev.poll(&mut mem));
    }

    #[test]
    fn input_keeps_newest_events_and_restores_pending_state() {
        let mut dev = VirtioInputDevice::tablet();
        let mut mem = memory();
        let mut events = bring_up(&mut dev, &mut mem, 2, 0x1000).remove(0);
        let batch: Vec<_> = (0..PENDING_EVENTS + 2).map(|i| VirtioInputEvent::new(EV_ABS, 0, i as i32)).collect();
        dev.inject_events(&batch[..3]);
        dev.inject_events(&batch);
        dev.inject_events(&[VirtioInputEvent::new(EV_SYN, 0, 0)]);
        assert_eq!(dev.dropped_events(), 6);
        assert_eq!(config(&mut dev, ABS_INFO, 1).len(), 20);
        let mut restored = VirtioInputDevice::default();
        crate::snapshot::round_trip(&dev, &mut restored);
        assert_eq!(restored.mmio_read(reg::CONFIG + 12, 4), 32767);
        assert_eq!(config(&mut restored, ID_SERIAL, 0), b"tablet");
        events.push(&mut mem, &[(0x9000, 8, true)]);
        assert!(restored.poll(&mut mem));
        assert_eq!(mem.slice(0x9000, 8).unwrap(), batch[3].to_le_bytes());
        restored.mmio_write(reg::STATUS, 4, 0, &mut mem);
        assert!(!restored.irq_pending());
        assert_eq!(restored.mmio_read(reg::CONFIG, 4), 0);
        assert!(restored.mmio.device().pending.is_empty());
        assert_eq!(restored.dropped_events(), 6);
    }

    #[test]
    fn input_validates_the_whole_chain_before_writing_any_event_bytes() {
        let mut dev = VirtioInputDevice::default();
        let mut mem = memory();
        let mut q = bring_up(&mut dev, &mut mem, 2, 0x1000).remove(0);
        mem.write_u64(0x9000, u64::MAX).unwrap();
        q.push(&mut mem, &[(0x9000, 8, true), (u64::MAX, 1, true)]);
        dev.inject_events(&[VirtioInputEvent::default()]);
        assert!(!dev.mmio_write(reg::QUEUE_NOTIFY, 4, u64::MAX, &mut mem));
        assert!(notify(&mut dev, &mut mem, 0));
        assert_ne!(dev.mmio_read(reg::STATUS, 4) as u32 & status::NEEDS_RESET, 0);
        assert_eq!(mem.read_u64(0x9000).unwrap(), u64::MAX);
        assert_eq!(q.pop_used(&mem), None);
    }

    #[test]
    fn input_rejects_bad_directions_short_buffers_invalid_heads_and_wrapping_addresses() {
        for (queue, gpa, len, writable) in [
            (0, 0x9000, 8, false), (0, 0x9000, 7, true), (0, 0xfff8, 9, true),
            (0, u64::MAX, 8, true), (1, 0x9000, 8, true), (1, 0x9000, 7, false),
            (1, u64::MAX, 8, false), (0, 0, 0, false), (1, 0, 0, false),
        ] {
            let mut dev = VirtioInputDevice::default();
            let mut mem = memory();
            let mut q = bring_up(&mut dev, &mut mem, 2, 0x1000).remove(queue);
            if len != 0 {
                q.push(&mut mem, &[(gpa, len, writable)]);
            } else if queue == 0 {
                q.publish(&mut mem, QSIZE);
            } else {
                dev.mmio_write(reg::QUEUE_READY, 4, 0, &mut mem);
                dev.mmio_write(reg::QUEUE_DRIVER_LOW, 4, 0xffff_fffe, &mut mem);
                dev.mmio_write(reg::QUEUE_DRIVER_HIGH, 4, 0xffff_ffff, &mut mem);
                dev.mmio_write(reg::QUEUE_READY, 4, 1, &mut mem);
            }
            dev.inject_events(&[VirtioInputEvent::default()]);
            assert!(dev.poll(&mut mem));
            assert_ne!(dev.mmio_read(reg::STATUS, 4) as u32 & status::NEEDS_RESET, 0);
            assert_eq!(dev.mmio_read(reg::INTERRUPT_STATUS, 4), u64::from(INT_CONFIG));
            assert_eq!(q.pop_used(&mem), None);
            assert!(!dev.poll(&mut mem));
        }
    }
}
