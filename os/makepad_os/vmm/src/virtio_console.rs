//! A VirtIO console (device ID 3): the guest's `hvc0`, for boot logs and an emergency shell.
//! Queue 0 carries host-to-guest bytes, queue 1 guest-to-host.

use std::collections::VecDeque;

use crate::guest_mem::GuestMemory;
use crate::virtio_mmio::{config_bytes, ChainReader, ChainWriter, QueueError, VirtioDevice, Virtqueue, VIRTIO_ID_CONSOLE};

/// Guest output held for the host before the device stops taking more (the guest's writes
/// then wait in its queue; nothing is dropped).
pub const CONSOLE_HOST_BUFFER: usize = 256 * 1024;

#[derive(Default)]
pub struct VirtioConsoleDevice {
    input: VecDeque<u8>,
    output: Vec<u8>,
    /// Bytes cut from guest chains longer than `CONSOLE_HOST_BUFFER` (a hostile guest only:
    /// the hvc driver writes page-sized buffers).
    pub truncated: u64,
}

impl VirtioConsoleDevice {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bytes for the guest to read; they go out as the guest gives receive buffers.
    pub fn push_input(&mut self, data: &[u8]) {
        self.input.extend(data);
    }

    /// What the guest wrote since the last call.
    pub fn take_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.output)
    }
}

impl VirtioDevice for VirtioConsoleDevice {
    fn device_id(&self) -> u32 {
        VIRTIO_ID_CONSOLE
    }

    fn features(&self) -> u64 {
        0
    }

    fn queue_count(&self) -> usize {
        2
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        // cols, rows (u16 each), max_nr_ports, emerg_wr (u32 each).
        let mut config = [0u8; 12];
        config[0..2].copy_from_slice(&80u16.to_le_bytes());
        config[2..4].copy_from_slice(&24u16.to_le_bytes());
        config[4..8].copy_from_slice(&1u32.to_le_bytes());
        config_bytes(&config, offset, data);
    }

    fn process(&mut self, queues: &mut [Virtqueue], mem: &mut GuestMemory) -> Result<bool, QueueError> {
        let mut used = false;
        let (rx, tx) = queues.split_at_mut(1);
        let (rx, tx) = (&mut rx[0], &mut tx[0]);
        while self.output.len() < CONSOLE_HOST_BUFFER {
            let Some(chain) = tx.pop(mem)? else { break };
            let mut reader = ChainReader::new(&chain.readable);
            let mut buf = [0u8; 1024];
            let mut room = CONSOLE_HOST_BUFFER;
            while room > 0 {
                let n = reader.read(mem, &mut buf[..room.min(1024)])?;
                if n == 0 {
                    break;
                }
                self.output.extend_from_slice(&buf[..n]);
                room -= n;
            }
            self.truncated += reader.remaining();
            tx.push_used(mem, chain.head, 0)?;
            used = true;
        }
        while !self.input.is_empty() {
            let Some(chain) = rx.pop(mem)? else { break };
            let mut writer = ChainWriter::new(&chain.writable);
            while writer.remaining() > 0 && !self.input.is_empty() {
                let (front, _) = self.input.as_slices();
                let n = writer.write(mem, front)?;
                self.input.drain(..n);
            }
            rx.push_used(mem, chain.head, writer.written())?;
            used = true;
        }
        Ok(used)
    }

    fn reset(&mut self) {
        self.input.clear();
    }
}
