//! NCM transfer blocks. Validate a whole received NTB before delivering any
//! datagram: a bad later NDP cannot result in a partially delivered batch.
use crate::TIMEOUT_MS;
use alloc::{vec, vec::Vec};
use makepad_os_core::{
    abi::crc32_ieee,
    safe_hw::{UsbDeviceCap, UsbError},
    usb::SetupPacket,
};

const NTH: usize = 12;
const MAX_INPUT: usize = 16 * 1024;
const MAX_NDPS: usize = 16;

fn word(b: &[u8], at: usize) -> usize {
    usize::from(u16::from_le_bytes([b[at], b[at + 1]]))
}

fn put_word(b: &mut [u8], at: usize, n: usize) {
    b[at..at + 2].copy_from_slice(&(n as u16).to_le_bytes());
}

struct Layout {
    max: usize,
    divisor: usize,
    remainder: usize,
    alignment: usize,
}

impl Layout {
    // Each direction occupies ten fixed bytes of the 28-byte parameter reply.
    fn parameters(p: &[u8], limit: usize) -> Result<Self, UsbError> {
        let max = u32::from_le_bytes([p[0], p[1], p[2], p[3]]) as usize;
        let divisor = word(p, 4);
        let remainder = word(p, 6);
        let alignment = word(p, 8);
        if max < 2048 || divisor == 0 || remainder >= divisor || alignment < 4 || !alignment.is_power_of_two() {
            return Err(UsbError::InvalidArg);
        }
        Ok(Self { max: max.min(limit), divisor, remainder, alignment })
    }

    fn next_frame(&self, cursor: usize) -> usize {
        // USB-IF NCM aligns the Ethernet payload, 14 bytes after its header.
        cursor + (self.remainder + self.divisor - (cursor + 14) % self.divisor) % self.divisor
    }
}

pub(crate) struct Ncm {
    input: Layout,
    output: Layout,
    device_out_max: usize,
    max_datagrams: usize,
    sequence: u16,
    tx: Vec<u8>,
    occupied: Vec<u8>,
}

impl Ncm {
    pub fn negotiate(dev: &mut impl UsbDeviceCap, comm: u8) -> Result<Self, UsbError> {
        let index = u16::from(comm);
        let mut p = [0; 28];
        let setup = SetupPacket::class_interface_in(0x80, 0, index, 28);
        if dev.control_transfer(setup, &mut p, TIMEOUT_MS)? != 28 || word(&p, 0) != 28 || word(&p, 2) & 1 == 0 {
            return Err(UsbError::Io);
        }
        let input = Layout::parameters(&p[4..14], MAX_INPUT)?;
        let output = Layout::parameters(&p[16..26], u16::MAX as usize)?;
        let device_out_max = u32::from_le_bytes([p[16], p[17], p[18], p[19]]) as usize;
        let max_datagrams = word(&p, 26);
        if word(&p, 2) & 2 != 0 {
            let setup = SetupPacket::class_interface_out(0x84, 0, index, 0); // SET_NTB_FORMAT(NTB16)
            if dev.control_transfer(setup, &mut [], TIMEOUT_MS)? != 0 {
                return Err(UsbError::Io);
            }
        }
        let setup = SetupPacket::class_interface_out(0x86, 0, index, 4);
        if dev.control_transfer(setup, &mut (input.max as u32).to_le_bytes(), TIMEOUT_MS)? != 4 {
            return Err(UsbError::Io);
        }
        let occupied = vec![0; input.max.div_ceil(8)];
        Ok(Self { input, output, device_out_max, max_datagrams, sequence: 0, tx: Vec::new(), occupied })
    }

    pub fn input_size(&self) -> usize {
        self.input.max
    }

    /// Build the longest prefix that fits the negotiated OUT transfer. One
    /// NDP after the last datagram means unused table slots consume no space.
    pub fn transmit(
        &mut self,
        dev: &mut impl UsbDeviceCap,
        f: &crate::desc::Function,
        frames: &[&[u8]],
    ) -> Result<usize, UsbError> {
        let mut end = NTH;
        let mut count = 0;
        for frame in frames {
            if self.max_datagrams != 0 && count == self.max_datagrams {
                break;
            }
            if !(14..=f.max_frame).contains(&frame.len()) {
                return Err(UsbError::InvalidArg);
            }
            let next = self.output.next_frame(end) + frame.len();
            let table = next.next_multiple_of(self.output.alignment);
            if table + 8 + 4 * (count + 2) > self.output.max {
                break;
            }
            end = next;
            count += 1;
        }
        if count == 0 {
            return Err(UsbError::InvalidArg);
        }
        let table = end.next_multiple_of(self.output.alignment);
        let ndp_len = 8 + 4 * (count + 1);
        let size = table + ndp_len;
        self.tx.clear();
        self.tx.resize(size, 0);
        let buf = &mut self.tx;
        buf[..4].copy_from_slice(b"NCMH");
        put_word(buf, 4, NTH);
        put_word(buf, 6, usize::from(self.sequence));
        put_word(buf, 8, size);
        put_word(buf, 10, table);
        buf[table..table + 4].copy_from_slice(b"NCM0");
        put_word(buf, table + 4, ndp_len);
        let mut cursor = NTH;
        for (i, frame) in frames[..count].iter().enumerate() {
            let at = self.output.next_frame(cursor);
            cursor = at + frame.len();
            buf[at..cursor].copy_from_slice(frame);
            put_word(buf, table + 8 + 4 * i, at);
            put_word(buf, table + 10 + 4 * i, frame.len());
        }
        crate::ecm::write_transfer(dev, f, buf, size < self.device_out_max)?;
        self.sequence = self.sequence.wrapping_add(1);
        Ok(count)
    }

    pub fn receive(
        &mut self,
        transfer: &[u8],
        max_frame: usize,
        mut emit: impl FnMut(&[u8]),
    ) -> Result<usize, UsbError> {
        if transfer.len() < NTH
            || transfer.len() > self.input.max
            || &transfer[..4] != b"NCMH"
            || word(transfer, 4) != NTH
        {
            return Err(UsbError::Io);
        }
        let size = match word(transfer, 8) {
            0 if transfer.len() < self.input.max => transfer.len(), // short-packet termination
            n if n >= NTH => n,
            _ => return Err(UsbError::Io),
        };
        let b = transfer.get(..size).ok_or(UsbError::Io)?;
        self.occupied[..size.div_ceil(8)].fill(0);
        self.claim(0, NTH)?;
        let mut next = word(b, 10);
        let mut tables = [0; MAX_NDPS];
        let mut count = 0;
        while next != 0 {
            let at = next;
            if count == tables.len() || at % self.input.alignment != 0 {
                return Err(UsbError::Io);
            }
            let header = b.get(at..at + 8).ok_or(UsbError::Io)?;
            let crc = match &header[..4] {
                b"NCM0" => false,
                b"NCM1" => true,
                _ => return Err(UsbError::Io),
            };
            let len = word(header, 4);
            let table = b.get(at..at + len).ok_or(UsbError::Io)?;
            if len < 16 || len % 4 != 0 {
                return Err(UsbError::Io);
            }
            self.claim(at, len)?; // rejects cycles and overlapping NDPs as well
            let mut terminated = false;
            for entry in table[8..].chunks_exact(4) {
                let start = word(entry, 0);
                let len = word(entry, 2);
                if start == 0 || len == 0 {
                    terminated = true;
                    break;
                }
                let data = b.get(start..start + len).ok_or(UsbError::Io)?;
                let payload_len = len.checked_sub(if crc { 4 } else { 0 }).ok_or(UsbError::Io)?;
                if !(14..=max_frame).contains(&payload_len) || (start + 14) % self.input.divisor != self.input.remainder
                {
                    return Err(UsbError::Io);
                }
                self.claim(start, len)?;
                if crc && data[payload_len..] != crc32_ieee(&data[..payload_len]).to_le_bytes() {
                    return Err(UsbError::Io);
                }
            }
            if !terminated {
                return Err(UsbError::Io);
            }
            tables[count] = at;
            count += 1;
            next = word(header, 6);
        }
        if count == 0 {
            return Err(UsbError::Io);
        }
        let mut delivered = 0;
        for &at in &tables[..count] {
            let crc_len = if b[at + 3] == b'1' { 4 } else { 0 };
            for entry in b[at + 8..at + word(b, at + 4)].chunks_exact(4) {
                let (start, len) = (word(entry, 0), word(entry, 2));
                if start == 0 || len == 0 {
                    break;
                }
                emit(&b[start..start + len - crc_len]);
                delivered += 1;
            }
        }
        Ok(delivered)
    }

    /// Mark a range already checked against the received block. The bitmap
    /// uses one bit per byte, so overlap detection costs O(block length).
    fn claim(&mut self, at: usize, len: usize) -> Result<(), UsbError> {
        for i in at..at + len {
            let bit = 1 << (i % 8);
            let byte = &mut self.occupied[i / 8];
            if *byte & bit != 0 {
                return Err(UsbError::Io);
            }
            *byte |= bit;
        }
        Ok(())
    }
}
