//! Venus v1.1.3, docs/hw/vmm/venus-wire.md §2. There is no packet length:
//! losing the boundary of even one parameter invalidates the entire stream.
use super::{ensure, Fatal, Result};

pub(super) struct Reader<'a> {
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    pub fn new(rest: &'a [u8]) -> Self { Self { rest } }
    pub fn remaining(&self) -> usize { self.rest.len() }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (data, rest) = self.rest.split_at_checked(n).ok_or(Fatal)?;
        self.rest = rest;
        Ok(data)
    }

    pub fn skip(&mut self, bytes: usize) -> Result<()> {
        self.take(bytes).map(|_| ())
    }

    pub fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().map_err(|_| Fatal)?))
    }

    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().map_err(|_| Fatal)?))
    }

    pub fn command(&mut self) -> Result<(u32, bool)> {
        let op = self.u32()?;
        let flags = self.u32()?;
        ensure(flags <= 1)?;
        Ok((op, flags != 0))
    }

    pub fn ptr(&mut self) -> Result<()> { ensure(self.u64()? == 1) }
    pub fn null(&mut self) -> Result<()> { ensure(self.u64()? == 0) }

    pub fn present(&mut self) -> Result<bool> {
        match self.u64()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Fatal),
        }
    }

    pub fn output(&mut self) -> Result<u64> {
        self.null()?; // pAllocator
        self.ptr()?;
        self.u64()
    }

    pub fn header(&mut self, ty: u32) -> Result<()> {
        ensure(self.u32()? == ty)?;
        self.null()
    }

    /// The caller consumes the bodies in reverse order. A type may occur
    /// at most once in any of the supported chains, bounding depth by schema.
    pub fn chain(&mut self, ty: u32, allowed: &[u32]) -> Result<Vec<u32>> {
        ensure(self.u32()? == ty)?;
        let mut types = Vec::new();
        while self.present()? {
            let child = self.u32()?;
            ensure(allowed.contains(&child) && !types.contains(&child))?;
            types.push(child);
        }
        Ok(types)
    }

    pub fn count(&mut self) -> Result<usize> {
        let n = self.u32()? as usize;
        self.array(n)?;
        // Input elements occupy at least a word. Empty _partial bodies
        // (enumerations) are handled separately using optional().
        ensure(n <= self.remaining() / 4)?;
        Ok(n)
    }

    pub fn array(&mut self, n: usize) -> Result<()> { ensure(self.u64()? == n as u64) }

    pub fn optional(&mut self, n: usize) -> Result<bool> {
        let len = self.u64()?;
        ensure(len == 0 || len == n as u64)?;
        Ok(len != 0)
    }

    fn packed(&mut self, n: u64) -> Result<&'a [u8]> {
        let len = usize::try_from(n).map_err(|_| Fatal)?;
        let bytes = self.take(len)?;
        self.skip(len.wrapping_neg() & 3)?;
        Ok(bytes)
    }

    pub fn blob(&mut self, n: u64) -> Result<&'a [u8]> {
        ensure(self.u64()? == n)?;
        self.packed(n)
    }

    pub fn optional_string(&mut self) -> Result<Option<&'a [u8]>> {
        let n = self.u64()?;
        if n == 0 { return Ok(None) }
        let bytes = self.packed(n)?;
        // Discard the terminator even when a guest omitted the final NUL.
        Ok(Some(&bytes[..bytes.len() - 1]))
    }

    pub fn string(&mut self) -> Result<String> {
        let bytes = self.optional_string()?.ok_or(Fatal)?;
        ensure(!bytes.contains(&0))?;
        String::from_utf8(bytes.to_vec()).map_err(|_| Fatal)
    }
}

#[derive(Default)]
pub(super) struct Writer(pub Vec<u8>);

impl Writer {
    pub fn u32(&mut self, n: u32) { self.0.extend_from_slice(&n.to_le_bytes()); }
    pub fn u64(&mut self, n: u64) { self.0.extend_from_slice(&n.to_le_bytes()); }
    pub fn words(&mut self, data: &[u32]) {
        for &v in data { self.u32(v); }
    }

    pub fn array(&mut self, data: &[u32]) {
        self.u64(data.len() as u64);
        self.words(data);
    }

    pub fn zeros(&mut self, len: usize) {
        self.0.resize(self.0.len() + len, 0);
    }

    pub fn created(&mut self, id: u64) {
        self.u32(0);
        self.u64(1);
        self.u64(id);
    }

    pub fn chain(&mut self, ty: u32, types: &[u32]) {
        self.u32(ty);
        for &child in types {
            self.u64(1);
            self.u32(child);
        }
        self.u64(0);
    }
}
