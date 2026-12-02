/* Copyright (c) 2001-2011 Timothy B. Terriberry
*/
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

/* Copyright (c) 2001-2011 Timothy B. Terriberry
   Copyright (c) 2008-2009 Xiph.Org Foundation */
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

/* Copyright (c) 2001-2011 Timothy B. Terriberry
   Copyright (c) 2008-2009 Xiph.Org Foundation */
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

/* Copyright (c) 2007 CSIRO
   Copyright (c) 2007-2009 Xiph.Org Foundation
   Written by Jean-Marc Valin */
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
// Ported to Rust from libopus 1.5.2 celt/entcode.c, entdec.c, entenc.c, laplace.c.

const TOP: u32 = 1 << 31;
const BOTTOM: u32 = TOP >> 8;
const CODE_SHIFT: u32 = 23;
const CODE_EXTRA: u32 = 7;
const UINT_BITS: u32 = 8;

fn ilog(value: u32) -> u32 {
    32 - value.leading_zeros()
}

fn tell_eighths(nbits_total: i32, rng: u32) -> u32 {
    const CORRECTION: [u32; 8] = [35733, 38967, 42495, 46340, 50535, 55109, 60097, 65535];
    let log = ilog(rng);
    let r = rng >> (log - 16);
    let bin = (r >> 12) - 8;
    let fraction = bin + u32::from(r > CORRECTION[bin as usize]);
    ((nbits_total as u32) << 3).wrapping_sub((log << 3) + fraction)
}

// Reserve unit frequency for at least 16 magnitudes of each sign.
fn laplace_freq1(fs: u32, decay: u32) -> u32 {
    ((32768 - 2 * 16 - fs) * (16384 - decay)) >> 15
}

pub(crate) struct RangeDecoder<'a> {
    buf: &'a [u8],
    offs: usize,
    end_offs: usize,
    end_window: u32,
    nend_bits: u32,
    nbits_total: i32,
    rng: u32,
    // Distance below the upper endpoint of the interval, less one.
    val: u32,
    scale: u32,
    rem: u32,
    error: bool,
}

impl<'a> RangeDecoder<'a> {
    pub(crate) fn new(buf: &'a [u8]) -> Self {
        let mut dec = Self {
            buf,
            offs: 0,
            end_offs: 0,
            end_window: 0,
            nend_bits: 0,
            nbits_total: 33 - 24, // Normalization reads three more bytes.
            rng: 1 << CODE_EXTRA,
            val: 0,
            scale: 0,
            rem: 0,
            error: false,
        };
        dec.rem = dec.read_byte();
        dec.val = dec.rng - 1 - (dec.rem >> (8 - CODE_EXTRA));
        dec.normalize();
        dec
    }

    /// Exclude the redundant CELT frame after SILK has consumed its symbols.
    pub(crate) fn shrink_by(&mut self, bytes: usize) {
        self.buf = &self.buf[..self.buf.len() - bytes];
    }

    fn read_byte(&mut self) -> u32 {
        if self.offs >= self.buf.len() {
            return 0;
        }
        let byte = self.buf[self.offs];
        self.offs += 1;
        u32::from(byte)
    }

    fn read_end_byte(&mut self) -> u32 {
        if self.end_offs >= self.buf.len() {
            return 0;
        }
        self.end_offs += 1;
        u32::from(self.buf[self.buf.len() - self.end_offs])
    }

    fn normalize(&mut self) {
        while self.rng <= BOTTOM {
            self.nbits_total = self.nbits_total.wrapping_add(8);
            self.rng <<= 8;
            let previous = self.rem;
            self.rem = self.read_byte();
            let sym = ((previous << 8) | self.rem) >> (8 - CODE_EXTRA);
            self.val = ((self.val << 8) | (!sym & 255)) & (TOP - 1);
        }
    }

    /// Return a cumulative frequency. Advance with the interval containing it.
    pub(crate) fn decode(&mut self, ft: u32) -> u32 {
        self.scale = self.rng / ft;
        ft - (self.val / self.scale + 1).min(ft)
    }

    pub(crate) fn decode_bin(&mut self, bits: u32) -> u32 {
        self.scale = self.rng >> bits;
        let ft = 1 << bits;
        ft - (self.val / self.scale + 1).min(ft)
    }

    pub(crate) fn update(&mut self, fl: u32, fh: u32, ft: u32) {
        let above = self.scale * (ft - fh);
        self.val -= above;
        self.rng = if fl == 0 {
            self.rng - above
        } else {
            self.scale * (fh - fl)
        };
        self.normalize();
    }

    pub(crate) fn bit_logp(&mut self, logp: u32) -> bool {
        let split = self.rng >> logp;
        let one = self.val < split;
        if one {
            self.rng = split;
        } else {
            self.val -= split;
            self.rng -= split;
        }
        self.normalize();
        one
    }

    /// The inverse CDF is non-increasing and ends in zero.
    pub(crate) fn icdf(&mut self, icdf: &[u8], ftb: u32) -> usize {
        let scale = self.rng >> ftb;
        let mut upper = self.rng;
        for (index, &entry) in icdf.iter().enumerate() {
            let lower = scale * u32::from(entry);
            if self.val >= lower {
                self.val -= lower;
                self.rng = upper - lower;
                self.normalize();
                return index;
            }
            upper = lower;
        }
        unreachable!("the terminal zero covers the remaining range")
    }

    pub(crate) fn uint(&mut self, ft: u32) -> u32 {
        debug_assert!(ft > 1);
        let max = ft - 1;
        let low_bits = ilog(max).saturating_sub(UINT_BITS);
        let total = (max >> low_bits) + 1;
        let high = self.decode(total);
        self.update(high, high + 1, total);
        let value = (high << low_bits) | self.bits(low_bits);
        if value > max {
            self.error = true;
            return max;
        }
        value
    }

    pub(crate) fn bits(&mut self, bits: u32) -> u32 {
        debug_assert!(bits <= 25);
        if self.nend_bits < bits {
            loop {
                let next = self.read_end_byte();
                self.end_window |= next << self.nend_bits;
                self.nend_bits += 8;
                if self.nend_bits > 24 {
                    break;
                }
            }
        }
        let result = self.end_window & ((1 << bits) - 1);
        self.end_window >>= bits;
        self.nend_bits -= bits;
        self.nbits_total = self.nbits_total.wrapping_add(bits as i32);
        result
    }

    pub(crate) fn laplace_decode(&mut self, mut fs: u32, decay: u32) -> i32 {
        let fm = self.decode_bin(15);
        let mut fl = 0;
        let mut value = 0;
        if fm >= fs {
            value = 1;
            fl = fs;
            fs = laplace_freq1(fs, decay) + 1;
            while fs > 1 && fm >= fl + 2 * fs {
                fl += 2 * fs;
                fs = (((2 * fs - 2) * decay) >> 15) + 1;
                value += 1;
            }
            if fs == 1 {
                let extra = (fm - fl) >> 1;
                value += extra as i32;
                fl += 2 * extra;
            }
            if fm < fl + fs {
                value = -value;
            } else {
                fl += fs;
            }
        }
        let fh = (fl + fs).min(32768);
        debug_assert!(fl < 32768 && fs > 0 && fl <= fm && fm < fh);
        self.update(fl, fh, 32768);
        value
    }

    /// Account for the unused bits of a signalled silence frame (CELT).
    pub(crate) fn add_to_nbits_total(&mut self, bits: i32) {
        self.nbits_total += bits;
    }

    pub(crate) fn tell(&self) -> i32 {
        self.nbits_total.wrapping_sub(ilog(self.rng) as i32)
    }

    pub(crate) fn tell_frac(&self) -> u32 {
        tell_eighths(self.nbits_total, self.rng)
    }

    pub(crate) fn rng(&self) -> u32 {
        self.rng
    }

    pub(crate) fn storage(&self) -> usize {
        self.buf.len()
    }

    /// Front bytes read (ec_range_bytes), including lookahead.
    #[cfg(test)]
    pub(crate) fn bytes_used(&self) -> usize {
        self.offs
    }

    pub(crate) fn error(&self) -> bool {
        self.error
    }
}

pub(crate) enum Coder<'a, 'b> {
    Enc(&'a mut RangeEncoder<'b>),
    Dec(&'a mut RangeDecoder<'b>),
}

impl Coder<'_, '_> {
    pub(crate) fn encoding(&self) -> bool {
        matches!(self, Self::Enc(_))
    }

    pub(crate) fn raw_bit(&mut self, bit: bool) -> bool {
        match self {
            Self::Enc(enc) => {
                enc.bits(u32::from(bit), 1);
                bit
            }
            Self::Dec(dec) => dec.bits(1) != 0,
        }
    }

    pub(crate) fn bit_logp(&mut self, bit: bool, logp: u32) -> bool {
        match self {
            Self::Enc(enc) => {
                enc.bit_logp(bit, logp);
                bit
            }
            Self::Dec(dec) => dec.bit_logp(logp),
        }
    }

    pub(crate) fn uint(&mut self, value: u32, ft: u32) -> u32 {
        match self {
            Self::Enc(enc) => {
                enc.uint(value, ft);
                value
            }
            Self::Dec(dec) => dec.uint(ft),
        }
    }

    pub(crate) fn tell(&self) -> i32 {
        match self {
            Self::Enc(enc) => enc.tell(),
            Self::Dec(dec) => dec.tell(),
        }
    }

    pub(crate) fn tell_frac(&self) -> u32 {
        match self {
            Self::Enc(enc) => enc.tell_frac(),
            Self::Dec(dec) => dec.tell_frac(),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct EncState {
    storage: usize,
    offs: usize,
    end_offs: usize,
    end_window: u32,
    nend_bits: u32,
    nbits_total: i32,
    rng: u32,
    val: u32,
    rem: Option<u8>,
    pending: u32,
    error: bool,
}

pub(crate) struct RangeEncoder<'a> {
    buf: &'a mut [u8],
    storage: usize,
    offs: usize,
    end_offs: usize,
    end_window: u32,
    nend_bits: u32,
    nbits_total: i32,
    rng: u32,
    val: u32,
    // The last byte and run of 0xff bytes awaiting a carry.
    rem: Option<u8>,
    pending: u32,
    error: bool,
}

impl<'a> RangeEncoder<'a> {
    pub(crate) fn new(buf: &'a mut [u8]) -> Self {
        Self {
            storage: buf.len(),
            buf,
            offs: 0,
            end_offs: 0,
            end_window: 0,
            nend_bits: 0,
            nbits_total: 33,
            rng: TOP,
            val: 0,
            rem: None,
            pending: 0,
            error: false,
        }
    }

    // Bytes before a saved offs are final. A later carry changes only rem
    // and the pending run, both in the state. Coarse-energy trials write no
    // raw bits, so only the new front bytes need saving beside the counters.
    pub(crate) fn state(&self) -> EncState {
        EncState {
            storage: self.storage,
            offs: self.offs,
            end_offs: self.end_offs,
            end_window: self.end_window,
            nend_bits: self.nend_bits,
            nbits_total: self.nbits_total,
            rng: self.rng,
            val: self.val,
            rem: self.rem,
            pending: self.pending,
            error: self.error,
        }
    }

    pub(crate) fn set_state(&mut self, state: EncState) {
        self.storage = state.storage;
        self.offs = state.offs;
        self.end_offs = state.end_offs;
        self.end_window = state.end_window;
        self.nend_bits = state.nend_bits;
        self.nbits_total = state.nbits_total;
        self.rng = state.rng;
        self.val = state.val;
        self.rem = state.rem;
        self.pending = state.pending;
        self.error = state.error;
    }

    pub(crate) fn front(&self, from: usize, to: usize) -> &[u8] {
        &self.buf[from..to]
    }

    pub(crate) fn write_front(&mut self, at: usize, bytes: &[u8]) {
        self.buf[at..at + bytes.len()].copy_from_slice(bytes);
    }

    fn write_byte(&mut self, byte: u8) {
        if self.offs + self.end_offs >= self.storage {
            self.error = true;
        } else {
            self.buf[self.offs] = byte;
            self.offs += 1;
        }
    }

    fn write_end_byte(&mut self, byte: u8) {
        if self.offs + self.end_offs >= self.storage {
            self.error = true;
        } else {
            self.end_offs += 1;
            self.buf[self.storage - self.end_offs] = byte;
        }
    }

    fn carry_out(&mut self, symbol: u32) {
        if symbol == 255 {
            self.pending = self.pending.wrapping_add(1);
            return;
        }
        let carry = (symbol >> 8) as u8;
        if let Some(byte) = self.rem {
            self.write_byte(byte.wrapping_add(carry));
        }
        while self.pending > 0 {
            self.write_byte(255u8.wrapping_add(carry));
            self.pending -= 1;
        }
        self.rem = Some(symbol as u8);
    }

    fn normalize(&mut self) {
        while self.rng <= BOTTOM {
            self.carry_out(self.val >> CODE_SHIFT);
            self.val = (self.val << 8) & (TOP - 1);
            self.rng <<= 8;
            self.nbits_total = self.nbits_total.wrapping_add(8);
        }
    }

    fn encode_interval(&mut self, fl: u32, fh: u32, ft: u32, scale: u32) {
        if fl == 0 {
            self.rng -= scale * (ft - fh);
        } else {
            self.val = self.val.wrapping_add(self.rng - scale * (ft - fl));
            self.rng = scale * (fh - fl);
        }
        self.normalize();
    }

    pub(crate) fn encode(&mut self, fl: u32, fh: u32, ft: u32) {
        self.encode_interval(fl, fh, ft, self.rng / ft);
    }

    pub(crate) fn encode_bin(&mut self, fl: u32, fh: u32, bits: u32) {
        self.encode_interval(fl, fh, 1 << bits, self.rng >> bits);
    }

    pub(crate) fn bit_logp(&mut self, one: bool, logp: u32) {
        let split = self.rng >> logp;
        self.rng -= split;
        if one {
            self.val = self.val.wrapping_add(self.rng);
            self.rng = split;
        }
        self.normalize();
    }

    pub(crate) fn icdf(&mut self, index: usize, icdf: &[u8], ftb: u32) {
        let scale = self.rng >> ftb;
        let lower = u32::from(icdf[index]);
        if index == 0 {
            self.rng -= scale * lower;
        } else {
            let upper = u32::from(icdf[index - 1]);
            self.val = self.val.wrapping_add(self.rng - scale * upper);
            self.rng = scale * (upper - lower);
        }
        self.normalize();
    }

    pub(crate) fn uint(&mut self, value: u32, ft: u32) {
        debug_assert!(ft > 1 && value < ft);
        let max = ft - 1;
        let low_bits = ilog(max).saturating_sub(UINT_BITS);
        let high = value >> low_bits;
        self.encode(high, high + 1, (max >> low_bits) + 1);
        if low_bits > 0 {
            self.bits(value & ((1 << low_bits) - 1), low_bits);
        }
    }

    pub(crate) fn bits(&mut self, value: u32, bits: u32) {
        debug_assert!(bits > 0 && bits <= 25 && value < (1 << bits));
        if self.nend_bits + bits > 32 {
            while self.nend_bits >= 8 {
                self.write_end_byte(self.end_window as u8);
                self.end_window >>= 8;
                self.nend_bits -= 8;
            }
        }
        self.end_window |= value << self.nend_bits;
        self.nend_bits += bits;
        self.nbits_total = self.nbits_total.wrapping_add(bits as i32);
    }

    /// Return the signed value actually encoded. The unit-frequency tail is finite.
    pub(crate) fn laplace_encode(&mut self, value: i32, mut fs: u32, decay: u32) -> i32 {
        let mut fl = 0;
        let mut encoded = value;
        if value != 0 {
            let magnitude = value.unsigned_abs();
            let negative = value < 0;
            let mut i = 1;
            fl = fs;
            fs = laplace_freq1(fs, decay);
            while fs > 0 && i < magnitude {
                fl += 2 * fs + 2;
                fs = (2 * fs * decay) >> 15;
                i += 1;
            }
            if fs == 0 {
                let count = (32768 - fl + u32::from(negative)) >> 1;
                let extra = (magnitude - i).min(count - 1);
                fl += 2 * extra + u32::from(!negative);
                fs = 1;
                encoded = (i + extra) as i32;
                if negative {
                    encoded = -encoded;
                }
            } else {
                fs += 1;
                if !negative {
                    fl += fs;
                }
            }
            debug_assert!(fl + fs <= 32768 && fs > 0);
        }
        self.encode_bin(fl, fl + fs, 15);
        encoded
    }

    pub(crate) fn shrink(&mut self, size: usize) {
        debug_assert!(self.offs + self.end_offs <= size && size <= self.storage);
        let start = self.storage - self.end_offs;
        self.buf.copy_within(start..self.storage, size - self.end_offs);
        self.storage = size;
    }

    pub(crate) fn done(&mut self) {
        // Select the shortest prefix whose every completion lies in our interval.
        let mut bits = (32 - ilog(self.rng)) as i32;
        let mut mask = (TOP - 1) >> bits;
        let mut end = self.val.wrapping_add(mask) & !mask;
        if end | mask >= self.val.wrapping_add(self.rng) {
            bits += 1;
            mask >>= 1;
            end = self.val.wrapping_add(mask) & !mask;
        }
        while bits > 0 {
            self.carry_out(end >> CODE_SHIFT);
            end = (end << 8) & (TOP - 1);
            bits -= 8;
        }
        if self.rem.is_some() || self.pending > 0 {
            self.carry_out(0);
        }

        let mut window = self.end_window;
        let mut used = self.nend_bits;
        while used >= 8 {
            self.write_end_byte(window as u8);
            window >>= 8;
            used -= 8;
        }
        if self.error {
            return;
        }
        let raw_start = self.storage - self.end_offs;
        self.buf[self.offs..raw_start].fill(0);
        if used > 0 {
            if raw_start == 0 {
                self.error = true;
                return;
            }
            // Raw bits may share the free low bits of the last coded byte.
            let free = (-bits) as u32;
            if self.offs == raw_start && free < used {
                window &= (1 << free) - 1;
                self.error = true;
            }
            self.buf[raw_start - 1] |= window as u8;
        }
    }

    /// Account for the unused bits of a signalled silence frame (CELT).
    pub(crate) fn add_to_nbits_total(&mut self, bits: i32) {
        self.nbits_total += bits;
    }

    pub(crate) fn tell(&self) -> i32 {
        self.nbits_total.wrapping_sub(ilog(self.rng) as i32)
    }

    pub(crate) fn tell_frac(&self) -> u32 {
        tell_eighths(self.nbits_total, self.rng)
    }

    pub(crate) fn rng(&self) -> u32 {
        self.rng
    }

    /// Front bytes written (ec_range_bytes). The raw tail is counted separately.
    pub(crate) fn bytes_used(&self) -> usize {
        self.offs
    }

    pub(crate) fn error(&self) -> bool {
        self.error
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Random(u32);

    impl Random {
        fn next(&mut self) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 17;
            self.0 ^= self.0 << 5;
            self.0
        }
    }

    const ICDF: [u8; 5] = [210, 190, 40, 1, 0];

    #[derive(Debug)]
    enum Symbol {
        Interval { fl: u32, fh: u32, ft: u32 },
        Binary { fl: u32, fh: u32, bits: u32 },
        Bit(bool, u32),
        Icdf(usize),
        Uint(u32, u32),
        Raw(u32, u32),
        Laplace(i32, u32, u32),
    }

    impl Symbol {
        fn random(random: &mut Random) -> Self {
            match random.next() % 7 {
                0 => {
                    let ft = 1 + random.next() % 65535;
                    let fl = random.next() % ft;
                    let fh = fl + 1 + random.next() % (ft - fl);
                    Self::Interval { fl, fh, ft }
                }
                1 => {
                    let bits = 1 + random.next() % 15;
                    let ft = 1 << bits;
                    let fl = random.next() % ft;
                    let fh = fl + 1 + random.next() % (ft - fl);
                    Self::Binary { fl, fh, bits }
                }
                2 => Self::Bit(random.next() & 1 != 0, 1 + random.next() % 15),
                3 => Self::Icdf((random.next() % ICDF.len() as u32) as usize),
                4 => {
                    let ft = match random.next() % 3 {
                        0 => 2 + random.next() % 255,
                        1 => 257,
                        _ => random.next().max(2),
                    };
                    Self::Uint(random.next() % ft, ft)
                }
                5 => {
                    let bits = 1 + random.next() % 25;
                    Self::Raw(random.next() & ((1 << bits) - 1), bits)
                }
                _ => {
                    let value = match random.next() % 4 {
                        0 => i32::MIN,
                        1 => i32::MAX,
                        _ => (random.next() % 31) as i32 - 15,
                    };
                    Self::Laplace(value, 1 + random.next() % 32736, 1 + random.next() % 11456)
                }
            }
        }

        fn encode(&mut self, enc: &mut RangeEncoder<'_>) {
            match *self {
                Self::Interval { fl, fh, ft } => enc.encode(fl, fh, ft),
                Self::Binary { fl, fh, bits } => enc.encode_bin(fl, fh, bits),
                Self::Bit(one, logp) => enc.bit_logp(one, logp),
                Self::Icdf(index) => enc.icdf(index, &ICDF, 8),
                Self::Uint(value, ft) => enc.uint(value, ft),
                Self::Raw(value, bits) => enc.bits(value, bits),
                Self::Laplace(ref mut value, fs, decay) => {
                    *value = enc.laplace_encode(*value, fs, decay);
                }
            }
        }

        fn check_decoded(&self, dec: &mut RangeDecoder<'_>) {
            match *self {
                Self::Interval { fl, fh, ft } => {
                    let fm = dec.decode(ft);
                    assert!(fl <= fm && fm < fh, "frequency {fm} outside {self:?}");
                    dec.update(fl, fh, ft);
                }
                Self::Binary { fl, fh, bits } => {
                    let fm = dec.decode_bin(bits);
                    assert!(fl <= fm && fm < fh, "frequency {fm} outside {self:?}");
                    dec.update(fl, fh, 1 << bits);
                }
                Self::Bit(one, logp) => assert_eq!(dec.bit_logp(logp), one),
                Self::Icdf(index) => assert_eq!(dec.icdf(&ICDF, 8), index),
                Self::Uint(value, ft) => assert_eq!(dec.uint(ft), value),
                Self::Raw(value, bits) => assert_eq!(dec.bits(bits), value),
                Self::Laplace(value, fs, decay) => assert_eq!(dec.laplace_decode(fs, decay), value),
            }
        }
    }

    #[test]
    fn a_restored_state_recodes_identically() {
        fn prefix(enc: &mut RangeEncoder<'_>) {
            enc.bits(0x12345, 20);
            enc.bits(0xabcde, 20);
            for i in 0..20 {
                enc.uint(i, 31);
            }
        }
        fn trial(enc: &mut RangeEncoder<'_>, base: usize) {
            for i in 0..48 {
                enc.icdf((base + i) % ICDF.len(), &ICDF, 8);
            }
        }
        let mut straight = [0; 80];
        let mut enc = RangeEncoder::new(&mut straight);
        prefix(&mut enc);
        trial(&mut enc, 1);
        enc.done();
        assert!(!enc.error());
        let final_range = enc.rng();

        let mut restored = [0; 80];
        let mut enc = RangeEncoder::new(&mut restored);
        prefix(&mut enc);
        let start = enc.state();
        trial(&mut enc, 1);
        let end = enc.state();
        let mut saved_bytes = [0; 1275];
        let span = &mut saved_bytes[..end.offs - start.offs];
        assert!(!span.is_empty());
        span.copy_from_slice(enc.front(start.offs, end.offs));
        enc.set_state(start);
        trial(&mut enc, 3);
        assert_ne!(enc.front(start.offs, end.offs), span);
        enc.set_state(end);
        enc.write_front(start.offs, span);
        enc.done();
        assert!(!enc.error());
        assert_eq!(enc.rng(), final_range);
        assert_eq!(restored, straight);
    }

    #[test]
    fn symbols_round_trip_through_every_call() {
        let mut random = Random(0x7a91_58e3);
        let mut buffer = vec![0xa5; 40_000];
        let mut enc = RangeEncoder::new(&mut buffer);
        let coder = Coder::Enc(&mut enc);
        assert_eq!((coder.tell(), coder.tell_frac()), (1, 8));
        let mut expected = Vec::with_capacity(10_000);
        for _ in 0..10_000 {
            let mut symbol = Symbol::random(&mut random);
            symbol.encode(&mut enc);
            expected.push((symbol, enc.tell(), enc.tell_frac()));
        }
        // Shrink after raw bytes have reached the old end of the buffer.
        let size = (enc.tell() as usize + 7) / 8;
        enc.shrink(size);
        let final_range = enc.rng();
        enc.done();
        assert!(!enc.error(), "the tell budget must hold the final packet");
        assert!(enc.bytes_used() > 0 && enc.bytes_used() < size);

        let mut dec = RangeDecoder::new(&buffer[..size]);
        let coder = Coder::Dec(&mut dec);
        assert_eq!((coder.tell(), coder.tell_frac()), (1, 8));
        for (i, (symbol, tell, frac)) in expected.iter().enumerate() {
            symbol.check_decoded(&mut dec);
            assert_eq!((dec.tell(), dec.tell_frac()), (*tell, *frac), "symbol {i}: {symbol:?}");
        }
        assert_eq!(dec.rng(), final_range);
        assert!(!dec.error());
    }

    #[test]
    fn raw_bits_fill_from_the_end() {
        let mut buffer = [0xff; 5];
        let mut enc = RangeEncoder::new(&mut buffer);
        for one in [true, false, true, true] {
            enc.bit_logp(one, 1);
        }
        enc.bits(5, 3);
        enc.bits(0x139a, 13);
        enc.done();
        assert!(!enc.error());
        assert_eq!(enc.bytes_used(), 1);
        assert_eq!(enc.rng(), 0x0800_0000);
        // Four equiprobable bits give prefix 1011. ec_enc_bits appends at
        // the low end: 5 | (0x139a << 3) = 0x9cd5. Low byte is written last in memory.
        assert_eq!(buffer, [0xb0, 0, 0, 0x9c, 0xd5]);

        // The last coded byte has four free bits. A fifth raw bit signals
        // overflow while preserving the coded prefix and the four bits that fit.
        for (raw, bits, error) in [(15, 4, false), (31, 5, true)] {
            let mut guarded = [0xa5; 3];
            let mut enc = RangeEncoder::new(&mut guarded[1..2]);
            enc.encode_bin(11, 12, 4);
            enc.bits(raw, bits);
            enc.done();
            assert_eq!(enc.error(), error);
            assert_eq!(guarded, [0xa5, 0xbf, 0xa5]);
        }
        let mut enc = RangeEncoder::new(&mut []);
        enc.uint(256, 257);
        enc.done();
        assert!(enc.error());
    }

    #[test]
    fn a_short_buffer_reads_zeros() {
        let mut random = Random(0x59f2_ac6d);
        for i in 0..1000 {
            let mut bytes = [0; 8];
            let len = i % 9;
            for byte in &mut bytes[..len] {
                *byte = random.next() as u8;
            }
            let mut dec = RangeDecoder::new(&bytes[..len]);
            for _ in 0..64 {
                match random.next() % 5 {
                    0 => { dec.laplace_decode(12000, 8000); }
                    1 => { dec.icdf(&ICDF, 8); }
                    2 => { dec.uint(257); }
                    3 => { dec.bits(25); }
                    _ => { dec.bit_logp(3); }
                }
            }
            assert!(dec.bytes_used() <= len);
            for _ in 0..3 {
                dec.bits(24);
            }
            assert_eq!(dec.bits(25), 0, "raw reads beyond buffer {i}");
        }
        let mut empty = RangeDecoder::new(&[]);
        for _ in 0..64 {
            assert_eq!(empty.uint(256), 0, "zero-extended front bytes");
        }
        let mut invalid = RangeDecoder::new(&[255; 8]);
        assert_eq!(invalid.uint(257), 256);
        assert!(invalid.error(), "the high symbol and raw bit represent 257");
    }
}
