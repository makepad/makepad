//! CVPixelBuffer and IOSurface ownership stays with the worker's MLMultiArray.
use super::{dimensions, Id};
use crate::PixelBufferIo;
use makepad_ai_accel::{AccelError, AccelResult};
use makepad_objc_sys::{class, msg_send, sel, sel_impl, rc::StrongPtr};
use std::{ffi::c_void, ptr};

type Buffer = *mut c_void;

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    static kCVPixelBufferIOSurfacePropertiesKey: Id;
    fn CVPixelBufferCreate(allocator: Buffer, width: usize, height: usize, format: u32,
        attributes: Id, result: *mut Buffer) -> i32;
    fn CVPixelBufferRelease(pixel: Buffer);
    fn CVPixelBufferGetIOSurface(pixel: Buffer) -> Buffer;
    fn CVPixelBufferGetPixelFormatType(pixel: Buffer) -> u32;
    fn CVPixelBufferGetWidth(pixel: Buffer) -> usize;
    fn CVPixelBufferGetHeight(pixel: Buffer) -> usize;
    fn CVPixelBufferGetBytesPerRow(pixel: Buffer) -> usize;
    fn CVPixelBufferGetDataSize(pixel: Buffer) -> usize;
    fn CVPixelBufferLockBaseAddress(pixel: Buffer, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(pixel: Buffer, flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddress(pixel: Buffer) -> Buffer;
    fn getpagesize() -> i32;
}

#[link(name = "IOSurface", kind = "framework")]
extern "C" {
    fn IOSurfaceGetAllocSize(surface: Buffer) -> usize;
    fn IOSurfaceGetBytesPerRow(surface: Buffer) -> usize;
    fn IOSurfaceGetBaseAddress(surface: Buffer) -> Buffer;
}

struct Created(Buffer);

impl Drop for Created {
    fn drop(&mut self) {
        // SAFETY: exactly balances our successful CVPixelBufferCreate.
        unsafe { CVPixelBufferRelease(self.0) }
    }
}

pub(super) struct Locked(Buffer);

impl Locked {
    unsafe fn new(pixel: Buffer) -> Option<Self> {
        if pixel.is_null() || CVPixelBufferLockBaseAddress(pixel, 0) != 0 { return None }
        Some(Self(pixel))
    }

    pub(super) unsafe fn array(obj: Id) -> AccelResult<Self> {
        // SAFETY: the caller keeps the owning MLMultiArray alive through unlock.
        Self::new(msg_send![obj, pixelBuffer]).ok_or(AccelError::InvalidResource)
    }

    pub(super) fn base(&self) -> *mut u8 {
        // SAFETY: the buffer stays locked throughout this borrow.
        unsafe { CVPixelBufferGetBaseAddress(self.0).cast() }
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        // SAFETY: paired with the successful lock using identical flags.
        unsafe { CVPixelBufferUnlockBaseAddress(self.0, 0); }
    }
}

pub(super) unsafe fn create(layout: PixelBufferIo, shape: &[usize]) -> Option<StrongPtr> {
    // SAFETY: the caller holds an autorelease pool. Request a freshly owned,
    // non-planar L00h buffer. Never interpret a foreign surface as a tensor.
    let props: Id = msg_send![class!(NSDictionary), dictionary];
    let attrs: Id = msg_send![class!(NSDictionary), dictionaryWithObject:props forKey:kCVPixelBufferIOSurfacePropertiesKey];
    let mut raw = ptr::null_mut();
    if CVPixelBufferCreate(ptr::null_mut(), layout.width, layout.height,
        PixelBufferIo::FORMAT, attrs, &mut raw) != 0 || raw.is_null() {
        return None;
    }
    let pixel = Created(raw);
    let surface = CVPixelBufferGetIOSurface(pixel.0);
    let len = layout.height.checked_mul(layout.row_bytes)?;
    if surface.is_null() || CVPixelBufferGetWidth(raw) != layout.width ||
        CVPixelBufferGetHeight(raw) != layout.height || CVPixelBufferGetDataSize(raw) < len ||
        IOSurfaceGetAllocSize(surface) < len || IOSurfaceGetBytesPerRow(surface) != layout.row_bytes {
        return None;
    }
    {
        let lock = Locked::new(raw)?;
        if !layout.accepts(CVPixelBufferGetPixelFormatType(raw), CVPixelBufferGetBytesPerRow(raw),
            lock.base() as usize, getpagesize() as usize) || IOSurfaceGetBaseAddress(surface) != lock.base().cast() {
            return None;
        }
        // SAFETY: freshly allocated, checked contiguous byte extent, exclusive lock.
        ptr::write_bytes(lock.base(), 0, len);
    }
    let obj: Id = msg_send![class!(MLMultiArray), alloc];
    let result: Id = msg_send![obj, initWithPixelBuffer:raw shape:dimensions(shape)];
    if result.is_null() { return None }
    let array = StrongPtr::new(result);
    let backing: Buffer = msg_send![result, pixelBuffer];
    let dtype: isize = msg_send![result, dataType];
    // Core ML retains the pixel buffer. Drop our create reference before use.
    (backing == pixel.0 && dtype == 0x10010).then_some(array)
}
