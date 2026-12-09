use crate::{SoftVmError, PAGE_SIZE, RAM_MAX};
use alloc::{
    boxed::Box,
    sync::Arc,
    vec::{Drain, Vec},
};

type Page = [u8; 4096];
static ZERO_PAGE: Page = [0; 4096];
pub const FULL_PAGE_LINE: u8 = 64;

#[derive(Clone)]
pub enum PageSlot {
    Zero,
    Private(Box<Page>),
    Shared(Arc<Page>),
}

impl PageSlot {
    fn ensure_private(&mut self) -> Result<&mut Page, SoftVmError> {
        match self {
            PageSlot::Private(page) => return Ok(page),
            PageSlot::Zero => *self = PageSlot::Private(alloc_page(None)?),
            PageSlot::Shared(src) => *self = PageSlot::Private(alloc_page(Some(src))?),
        }
        match self {
            PageSlot::Private(page) => Ok(page),
            _ => unreachable!("just promoted page"),
        }
    }
}

pub struct GuestRam {
    base: u64,
    valid_pages: usize,
    page_mask: usize,
    pages: Vec<PageSlot>,
    code_pages: Vec<u64>,
    pending_code_inval: Vec<u64>,
}

fn alloc_page(src: Option<&Page>) -> Result<Box<Page>, SoftVmError> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(4096).map_err(|_| SoftVmError::OutOfMemory)?;
    if let Some(page) = src {
        bytes.extend_from_slice(page);
    } else {
        bytes.resize(4096, 0);
    }
    bytes.into_boxed_slice().try_into().map_err(|_| SoftVmError::OutOfMemory)
}

pub fn decode_code_inval(entry: u64) -> (u32, Option<u8>) {
    ((entry >> 7) as u32, (entry & 64 == 0).then_some((entry & 63) as u8))
}

macro_rules! typed_access {
    ($read:ident, $write:ident, $ty:ty) => {
        pub fn $read(&self, pa: u64) -> Result<$ty, SoftVmError> {
            let mut bytes = [0; core::mem::size_of::<$ty>()];
            self.read_bytes(pa, &mut bytes)?;
            Ok(<$ty>::from_le_bytes(bytes))
        }
        pub fn $write(&mut self, pa: u64, value: $ty) -> Result<(), SoftVmError> {
            self.write_bytes(pa, &value.to_le_bytes())
        }
    };
}

impl GuestRam {
    pub fn new(base: u64, size_bytes: u64) -> Result<Self, SoftVmError> {
        if size_bytes == 0 || size_bytes & 4095 != 0 || size_bytes > RAM_MAX || base.checked_add(size_bytes).is_none() {
            return Err(SoftVmError::InvalidConfig("RAM extent"));
        }
        let valid_pages = (size_bytes >> 12) as usize;
        let cap = valid_pages.next_power_of_two();
        let mut pages = Vec::new();
        pages.try_reserve_exact(cap).map_err(|_| SoftVmError::OutOfMemory)?;
        pages.resize_with(cap, || PageSlot::Zero);
        let mut code_pages = Vec::new();
        let words = cap.div_ceil(64);
        code_pages.try_reserve_exact(words).map_err(|_| SoftVmError::OutOfMemory)?;
        code_pages.resize(words, 0);
        Ok(Self { base, valid_pages, page_mask: cap - 1, pages, code_pages, pending_code_inval: Vec::new() })
    }

    pub fn base(&self) -> u64 {
        self.base
    }
    pub fn size_bytes(&self) -> u64 {
        self.valid_pages as u64 * PAGE_SIZE
    }
    pub fn valid_pages(&self) -> usize {
        self.valid_pages
    }
    pub fn backing_len(&self) -> usize {
        self.pages.len()
    }
    pub fn page_mask(&self) -> usize {
        self.page_mask
    }

    pub fn pa_to_pfn(&self, pa: u64) -> Option<usize> {
        let pfn = pa.checked_sub(self.base)? >> 12;
        (pfn < self.valid_pages as u64).then_some(pfn as usize)
    }

    pub fn contains_range(&self, pa: u64, len: usize) -> bool {
        pa.checked_sub(self.base)
            .and_then(|off| off.checked_add(len as u64))
            .is_some_and(|end| end <= self.size_bytes())
    }

    pub fn read_page(&self, pfn: usize) -> &Page {
        if pfn >= self.valid_pages {
            return &ZERO_PAGE;
        }
        match &self.pages[pfn & self.page_mask] {
            PageSlot::Zero => &ZERO_PAGE,
            PageSlot::Private(page) => page,
            PageSlot::Shared(page) => page,
        }
    }

    fn page_fault(&self, pfn: usize, off: usize, len: usize) -> SoftVmError {
        let pa = self.base.saturating_add((pfn as u64).saturating_mul(PAGE_SIZE)).saturating_add(off as u64);
        SoftVmError::BusFault { pa, len, write: true }
    }

    fn reserve_invalidations(&mut self, n: usize) -> Result<(), SoftVmError> {
        self.pending_code_inval.try_reserve(n).map_err(|_| SoftVmError::OutOfMemory)
    }

    pub fn try_write_page_mut(&mut self, pfn: usize, line_idx: u8) -> Result<&mut Page, SoftVmError> {
        if pfn >= self.valid_pages {
            return Err(self.page_fault(pfn, 0, 4096));
        }
        let code = self.is_code_page(pfn);
        if code {
            self.reserve_invalidations(1)?;
        }
        let page = self.pages[pfn & self.page_mask].ensure_private()?;
        if code {
            self.pending_code_inval.push(((pfn as u64) << 7) | u64::from(line_idx.min(FULL_PAGE_LINE)));
        }
        Ok(page)
    }

    pub fn try_write_page_range_mut(&mut self, pfn: usize, off: usize, len: usize) -> Result<&mut Page, SoftVmError> {
        if pfn >= self.valid_pages || !off.checked_add(len).is_some_and(|end| end <= 4096) {
            return Err(self.page_fault(pfn, off, len));
        }
        if len == 0 || !self.is_code_page(pfn) {
            return self.pages[pfn & self.page_mask].ensure_private();
        }
        let first = off >> 6;
        let last = (off + len - 1) >> 6;
        let full = usize::from(FULL_PAGE_LINE);
        let lines = if last - first >= 4 { full..=full } else { first..=last };
        self.reserve_invalidations(lines.clone().count())?;
        let page = self.pages[pfn & self.page_mask].ensure_private()?;
        for line in lines {
            self.pending_code_inval.push(((pfn as u64) << 7) | line as u64);
        }
        Ok(page)
    }

    pub fn is_code_page(&self, pfn: usize) -> bool {
        pfn < self.valid_pages && self.code_pages[(pfn & self.page_mask) >> 6] & (1 << (pfn & 63)) != 0
    }

    pub fn mark_code_page(&mut self, pfn: usize) {
        if pfn < self.valid_pages {
            self.code_pages[(pfn & self.page_mask) >> 6] |= 1 << (pfn & 63);
        }
    }

    pub fn clear_code_page(&mut self, pfn: usize) {
        if pfn < self.valid_pages {
            self.code_pages[(pfn & self.page_mask) >> 6] &= !(1 << (pfn & 63));
        }
    }

    #[inline(always)]
    pub fn has_pending_code_inval(&self) -> bool {
        !self.pending_code_inval.is_empty()
    }

    pub fn drain_pending_code_inval(&mut self) -> Drain<'_, u64> {
        self.pending_code_inval.drain(..)
    }

    pub fn decode_code_inval(entry: u64) -> (u32, Option<u8>) {
        decode_code_inval(entry)
    }

    typed_access!(try_read_u8, try_write_u8, u8);
    typed_access!(try_read_u16, try_write_u16, u16);
    typed_access!(try_read_u32, try_write_u32, u32);
    typed_access!(try_read_u64, try_write_u64, u64);
    typed_access!(try_read_u128, try_write_u128, u128);

    fn checked_offset(&self, pa: u64, len: usize, write: bool) -> Result<u64, SoftVmError> {
        if self.contains_range(pa, len) {
            Ok(pa - self.base)
        } else {
            Err(SoftVmError::BusFault { pa, len, write })
        }
    }

    pub fn read_bytes(&self, pa: u64, mut dst: &mut [u8]) -> Result<(), SoftVmError> {
        let mut addr = self.checked_offset(pa, dst.len(), false)?;
        while !dst.is_empty() {
            let off = (addr & 4095) as usize;
            let n = dst.len().min(4096 - off);
            dst[..n].copy_from_slice(&self.read_page((addr >> 12) as usize)[off..off + n]);
            addr += n as u64;
            dst = &mut dst[n..];
        }
        Ok(())
    }

    // Prepare all allocations before a multi-page store can change guest bytes.
    fn write_range(&mut self, pa: u64, len: usize, mut copy: impl FnMut(usize, &mut [u8])) -> Result<(), SoftVmError> {
        let addr = self.checked_offset(pa, len, true)?;
        if len > 4096 - (addr & 4095) as usize {
            let end = addr + len as u64;
            let mut needed = 0;
            for pfn in (addr >> 12) as usize..=((end - 1) >> 12) as usize {
                self.pages[pfn & self.page_mask].ensure_private()?;
                if self.is_code_page(pfn) {
                    let page = (pfn as u64) << 12;
                    let first = (addr.saturating_sub(page)) >> 6;
                    let last = (end - 1 - page).min(4095) >> 6;
                    needed += if last - first >= 4 { 1 } else { (last - first + 1) as usize };
                }
            }
            self.reserve_invalidations(needed)?;
        }
        let mut copied = 0;
        while copied < len {
            let pos = addr + copied as u64;
            let off = (pos & 4095) as usize;
            let n = (len - copied).min(4096 - off);
            let page = self.try_write_page_range_mut((pos >> 12) as usize, off, n)?;
            copy(copied, &mut page[off..off + n]);
            copied += n;
        }
        Ok(())
    }

    pub fn write_bytes(&mut self, pa: u64, src: &[u8]) -> Result<(), SoftVmError> {
        self.write_range(pa, src.len(), |pos, dst| dst.copy_from_slice(&src[pos..pos + dst.len()]))
    }

    pub fn zero_range(&mut self, pa: u64, len: usize) -> Result<(), SoftVmError> {
        self.write_range(pa, len, |_, dst| dst.fill(0))
    }

    pub fn reclaim_zero_pages(&mut self) -> usize {
        let mut reclaimed = 0;
        for slot in &mut self.pages[..self.valid_pages] {
            if matches!(slot, PageSlot::Private(data) if data.iter().all(|&b| b == 0)) {
                *slot = PageSlot::Zero;
                reclaimed += 1;
            }
        }
        reclaimed
    }

    pub fn snapshot_pages(&mut self) -> Vec<PageSlot> {
        self.reclaim_zero_pages();
        for slot in &mut self.pages[..self.valid_pages] {
            if matches!(slot, PageSlot::Private(_)) {
                if let PageSlot::Private(page) = core::mem::replace(slot, PageSlot::Zero) {
                    *slot = PageSlot::Shared(Arc::from(page));
                }
            }
        }
        self.pages[..self.valid_pages].to_vec()
    }

    pub(crate) fn from_snapshot_pages(base: u64, pages: &[PageSlot]) -> Result<Self, SoftVmError> {
        let size = (pages.len() as u64).checked_mul(PAGE_SIZE).ok_or(SoftVmError::InvalidSnapshot("RAM extent"))?;
        let mut ram = Self::new(base, size)?;
        for (out, page) in ram.pages.iter_mut().zip(pages) {
            *out = match page {
                PageSlot::Zero => PageSlot::Zero,
                PageSlot::Shared(p) => PageSlot::Shared(p.clone()),
                PageSlot::Private(_) => return Err(SoftVmError::InvalidSnapshot("private snapshot page")),
            };
        }
        Ok(ram)
    }
}
