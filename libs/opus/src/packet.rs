/* Copyright (c) 2011 Xiph.Org Foundation, Skype Limited
   Written by Jean-Marc Valin and Koen Vos */
/*
   Redistribution and use in source and binary forms, with or without
   modification, are permitted provided that the following conditions
   are met:

   - Redistributions of source code must retain the above copyright
   notice, this list of conditions and the following disclaimer.

   - Redistributions in binary form must reproduce the above copyright
   notice, this list of conditions and the following disclaimer in the
   documentation and/or other materials provided with the distribution.

   THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
   ``AS IS'' AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
   LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
   A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT OWNER
   OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL,
   EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO,
   PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR
   PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF
   LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING
   NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS
   SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
*/

/* Copyright (c) 2010 Xiph.Org Foundation, Skype Limited
   Written by Jean-Marc Valin and Koen Vos */
/*
   Redistribution and use in source and binary forms, with or without
   modification, are permitted provided that the following conditions
   are met:

   - Redistributions of source code must retain the above copyright
   notice, this list of conditions and the following disclaimer.

   - Redistributions in binary form must reproduce the above copyright
   notice, this list of conditions and the following disclaimer in the
   documentation and/or other materials provided with the distribution.

   THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
   ``AS IS'' AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
   LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
   A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT OWNER
   OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL,
   EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT LIMITED TO,
   PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR
   PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF
   LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING
   NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS
   SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
*/
// Ported to Rust from libopus 1.5.2 src/opus.c and src/opus_decoder.c.

use crate::{Bandwidth, Error, Mode};

const MAX_COUNT: usize = 48;
const MAX_FRAME_BYTES: usize = 1275;
const MAX_SAMPLES: usize = 5760;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Toc {
    pub mode: Mode,
    pub bandwidth: Bandwidth,
    pub stereo: bool,
    /// One frame's length in 48 kHz frames: 120 ..= 2880.
    pub frame: u16,
    pub code: u8,
}

/// Decode the five configuration bits according to RFC 6716, Table 2.
pub fn toc(byte: u8) -> Toc {
    let config = byte >> 3;
    let (mode, bandwidth, frame) = match config {
        0..=11 => {
            let bandwidth = [Bandwidth::Narrow, Bandwidth::Medium, Bandwidth::Wide];
            let frames = [480, 960, 1920, 2880];
            (Mode::Silk, bandwidth[(config >> 2) as usize], frames[(config & 3) as usize])
        }
        12..=15 => {
            let bandwidth = if config < 14 { Bandwidth::SuperWide } else { Bandwidth::Full };
            (Mode::Hybrid, bandwidth, 480 << (config & 1))
        }
        _ => {
            let bandwidth = [Bandwidth::Narrow, Bandwidth::Wide, Bandwidth::SuperWide, Bandwidth::Full];
            (Mode::Celt, bandwidth[((config - 16) >> 2) as usize], 120 << (config & 3))
        }
    };
    Toc { mode, bandwidth, stereo: byte & 4 != 0, frame, code: byte & 3 }
}

/// The frames of one packet, borrowed. A frame can be empty.
pub struct Packet<'a> {
    pub toc: Toc,
    count: usize,
    frames: [&'a [u8]; MAX_COUNT],
}

impl<'a> Packet<'a> {
    pub fn frames(&self) -> &[&'a [u8]] {
        &self.frames[..self.count]
    }
}

fn header(packet: &[u8]) -> Result<(Toc, usize), Error> {
    let first = *packet.first().ok_or(Error::BadPacket)?;
    let toc = toc(first);
    let count = match toc.code {
        0 => 1,
        1 | 2 => 2,
        _ => usize::from(*packet.get(1).ok_or(Error::BadPacket)? & 63),
    };
    // Even at 120 samples per frame, at most 48 frames fit in 120 ms.
    if count == 0 || count * usize::from(toc.frame) > MAX_SAMPLES {
        return Err(Error::BadPacket);
    }
    Ok((toc, count))
}

/// The packet's whole duration in 48 kHz frames, from its first two bytes.
pub fn duration(packet: &[u8]) -> Result<u32, Error> {
    let (toc, count) = header(packet)?;
    Ok(u32::from(toc.frame) * count as u32)
}

fn take_byte(data: &mut &[u8]) -> Result<u8, Error> {
    let (&byte, rest) = data.split_first().ok_or(Error::BadPacket)?;
    *data = rest;
    Ok(byte)
}

fn parse_size(data: &mut &[u8]) -> Result<u16, Error> {
    let first = u16::from(take_byte(data)?);
    if first < 252 {
        Ok(first)
    } else {
        Ok(first + 4 * u16::from(take_byte(data)?))
    }
}

fn skip_padding(data: &mut &[u8]) -> Result<(), Error> {
    loop {
        let byte = take_byte(data)?;
        // Each 255 accounts for 254 trailing bytes and another length byte.
        // Remove each contribution immediately (RFC 8251 section 4).
        let pad = usize::from(byte.min(254));
        let end = data.len().checked_sub(pad).ok_or(Error::BadPacket)?;
        *data = &data[..end];
        if byte != 255 {
            return Ok(());
        }
    }
}

/// Parse a single packet whose total length is supplied by its transport.
pub fn parse(packet: &[u8]) -> Result<Packet<'_>, Error> {
    let (toc, count) = header(packet)?;
    let mut data = &packet[1..];
    let vbr = if toc.code == 3 {
        let flags = take_byte(&mut data)?;
        if flags & 0x40 != 0 {
            skip_padding(&mut data)?;
        }
        flags & 0x80 != 0
    } else {
        toc.code == 2
    };

    let mut sizes = [0u16; MAX_COUNT];
    if vbr {
        let mut explicit_bytes = 0;
        for size in &mut sizes[..count - 1] {
            *size = parse_size(&mut data)?;
            explicit_bytes += usize::from(*size);
        }
        let last = data.len().checked_sub(explicit_bytes).ok_or(Error::BadPacket)?;
        if last > MAX_FRAME_BYTES {
            return Err(Error::BadPacket);
        }
        sizes[count - 1] = last as u16;
    } else {
        let size = data.len() / count;
        if data.len() % count != 0 || size > MAX_FRAME_BYTES {
            return Err(Error::BadPacket);
        }
        sizes[..count].fill(size as u16);
    }

    let mut frames: [&[u8]; MAX_COUNT] = [&[]; MAX_COUNT];
    for i in 0..count {
        // The sizes above sum to exactly the unpadded payload length.
        let (frame, rest) = data.split_at(usize::from(sizes[i]));
        frames[i] = frame;
        data = rest;
    }
    Ok(Packet { toc, count, frames })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_toc_table() {
        use Bandwidth::*;
        use Mode::*;
        let silk = &[480, 960, 1920, 2880][..];
        let hybrid = &[480, 960][..];
        let celt = &[120, 240, 480, 960][..];
        let rows = [
            (Silk, Narrow, silk),
            (Silk, Medium, silk),
            (Silk, Wide, silk),
            (Hybrid, SuperWide, hybrid),
            (Hybrid, Full, hybrid),
            (Celt, Narrow, celt),
            (Celt, Wide, celt),
            (Celt, SuperWide, celt),
            (Celt, Full, celt),
        ];
        let mut config = 0;
        for (mode, bandwidth, frames) in rows {
            for &frame in frames {
                for flags in 0..8 {
                    let byte = (config << 3) | flags;
                    let expected = Toc { mode, bandwidth, stereo: flags >= 4, frame, code: flags % 4 };
                    assert_eq!(toc(byte), expected, "TOC {byte:#04x}");
                }
                config += 1;
            }
        }
        assert_eq!(config, 32);
    }

    #[test]
    fn frames_of_codes_0_to_3() {
        fn check(bytes: &[u8], expected: &[&[u8]]) {
            let packet = parse(bytes).unwrap();
            assert_eq!(packet.frames(), expected);
            assert_eq!(packet.toc, toc(bytes[0]));
        }
        fn bad(bytes: &[u8]) {
            assert!(matches!(parse(bytes), Err(Error::BadPacket)), "accepted {} bytes", bytes.len());
        }

        check(&[0], &[&[]]);
        check(&[0, 10, 20], &[&[10, 20]]);
        check(&[1, 10, 20, 30, 40], &[&[10, 20], &[30, 40]]);
        check(&[1], &[&[], &[]]);
        check(&[2, 0, 10], &[&[], &[10]]);
        check(&[2, 1, 10, 20, 30], &[&[10], &[20, 30]]);
        let mut two_byte_size = vec![2, 255, 255];
        two_byte_size.resize(3 + 1275, 10);
        two_byte_size.push(20);
        check(&two_byte_size, &[&two_byte_size[3..1278], &[20]]);

        check(&[3, 3, 10, 20, 30], &[&[10], &[20], &[30]]);
        check(&[3, 0x83, 0, 2, 10, 20, 30], &[&[], &[10, 20], &[30]]);
        check(&[3, 0x42, 1, 10, 20, 0xee], &[&[10], &[20]]);
        let mut padded = vec![3, 0xc2, 255, 255, 1, 1, 10, 20, 30];
        padded.resize(padded.len() + 2 * 254 + 1, 0xef);
        check(&padded, &[&[10], &[20, 30]]);
        let boundary = parse(&[0x83, 48]).unwrap();
        assert_eq!(boundary.frames().len(), 48);
        assert!(boundary.frames().iter().all(|frame| frame.is_empty()));

        bad(&[]);                            // R1: missing TOC
        bad(&[0; 1277]);                     // R2: implicit frame is 1276 bytes
        bad(&[1, 10]);                       // R3: odd CBR body
        bad(&[2]);                           // R4: no length field
        bad(&[2, 252]);                      // truncated two-byte length
        bad(&[2, 2, 10]);                    // first frame extends past end
        bad(&[3, 0]);                        // R5: zero frames
        bad(&[0xfb, 7]);                     // 7 × 20 ms
        bad(&[0x83, 49]);                    // 49 × 2.5 ms
        bad(&[3]);                           // R6/R7: missing count
        bad(&[3, 3, 10]);                    // R6: CBR remainder
        bad(&[3, 0x41]);                     // missing padding length
        bad(&[3, 0x41, 255]);                // missing continuation and padding
        bad(&[3, 0x41, 2, 0xee]);            // insufficient padding
        bad(&[3, 0x83, 1]);                  // R7: missing VBR length
        bad(&[3, 0x83, 2, 2, 10, 20, 30]);   // explicit sizes exceed payload
        bad(&[3, 0xc2, 2, 1, 0xee, 0xee]);   // padding cannot supply a frame
    }

    #[test]
    fn duration_of_our_packets() {
        for (byte, frames) in [(0xfc, 960), (0xb8, 960), (0xf4, 480)] {
            assert_eq!(duration(&[byte, 0xaa]), Ok(frames));
        }
        assert_eq!(duration(&[0x83, 48]), Ok(5760));
        assert_eq!(duration(&[0xf9]), Ok(1920), "only the header is needed");
        assert_eq!(duration(&[0xfa]), Ok(1920));
        assert_eq!(duration(&[]), Err(Error::BadPacket));
        assert_eq!(duration(&[3]), Err(Error::BadPacket));
        assert_eq!(duration(&[3, 0]), Err(Error::BadPacket));
        assert_eq!(duration(&[0xfb, 7]), Err(Error::BadPacket));
    }

    #[test]
    fn any_bytes_parse_without_a_panic() {
        let mut state = 0x51c3_f028u32;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        let mut buffer = [0; 64];
        for _ in 0..10_000 {
            let len = (next() % 65) as usize;
            let bytes = &mut buffer[..len];
            for byte in bytes.iter_mut() {
                *byte = next() as u8;
            }
            let samples = duration(bytes);
            if let Ok(samples) = samples {
                assert!((120..=5760).contains(&samples));
            }
            if let Ok(packet) = parse(bytes) {
                let frames = packet.frames();
                assert!((1..=48).contains(&frames.len()));
                let total = u32::from(packet.toc.frame) * frames.len() as u32;
                assert!(total <= 5760);
                assert_eq!(samples, Ok(total));
                let start = bytes.as_ptr() as usize;
                let end = start + bytes.len();
                let mut previous_end = start + 1;
                for frame in frames {
                    let position = frame.as_ptr() as usize;
                    assert!(frame.len() <= 1275);
                    assert!(previous_end <= position && position <= end);
                    assert!(frame.len() <= end - position);
                    previous_end = position + frame.len();
                }
            }
        }
    }
}
