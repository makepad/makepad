//! Worker-local Core ML objects. No Objective-C object crosses a queue.
use crate::ComputeUnits;
use makepad_ai_accel::{AccelError, AccelResult, StorageEncoding, TensorSpec, UnsupportedReason};
use makepad_objc_sys::{class, msg_send, sel, sel_impl, rc::{autoreleasepool, StrongPtr}, runtime::{BOOL, NO, Object}};
use std::{ffi::{c_char, CStr, CString}, os::unix::ffi::OsStrExt, path::{Path, PathBuf}, ptr};

#[link(name = "CoreML", kind = "framework")]
extern "C" {}

#[link(name = "Foundation", kind = "framework")]
extern "C" {}

type Id = *mut Object;

pub(crate) struct Model(StrongPtr);

#[derive(Clone)]
pub(crate) struct Array {
    obj: StrongPtr,
    half: bool,
    pixel: bool,
    count: usize,
}

#[path = "iosurface.rs"]
mod iosurface;

pub(crate) fn version() -> AccelResult<Vec<u8>> {
    #[repr(C)]
    struct OperatingSystemVersion {
        major: isize,
        minor: isize,
        patch: isize,
    }
    // SAFETY: NSProcessInfo and its immutable version string outlive the copy.
    // NSOperatingSystemVersion consists of three NSInteger fields.
    autoreleasepool(|| unsafe {
        let info: Id = msg_send![class!(NSProcessInfo), processInfo];
        let minimum = OperatingSystemVersion { major: 13, minor: 0, patch: 0 };
        let supported: BOOL = msg_send![info, isOperatingSystemAtLeastVersion:minimum];
        if supported == NO { return Err(AccelError::Unsupported(UnsupportedReason::Backend)) }
        let version: Id = msg_send![info, operatingSystemVersionString];
        let text: *const c_char = msg_send![version, UTF8String];
        if text.is_null() { return Err(AccelError::InvalidResource) }
        Ok(CStr::from_ptr(text).to_bytes().to_vec())
    })
}

unsafe fn string(s: &[u8]) -> AccelResult<Id> {
    let c = CString::new(s).map_err(|_| AccelError::InvalidResource)?;
    // SAFETY: NSString copies the terminated UTF-8 bytes. Caller holds the pool.
    let result: Id = msg_send![class!(NSString), stringWithUTF8String:c.as_ptr()];
    if result.is_null() { return Err(AccelError::InvalidResource) }
    Ok(result)
}

unsafe fn url(path: &Path) -> AccelResult<Id> {
    let path = string(path.as_os_str().as_bytes())?;
    // SAFETY: path is a live NSString for the duration of this pool.
    let result: Id = msg_send![class!(NSURL), fileURLWithPath:path];
    if result.is_null() { return Err(AccelError::InvalidResource) }
    Ok(result)
}

unsafe fn checked(value: Id, error: Id) -> AccelResult<Id> {
    if !value.is_null() { return Ok(value) }
    if !error.is_null() {
        // SAFETY: only called with NSError out parameters while the pool is live.
        let desc: Id = msg_send![error, localizedDescription];
        let text: *const c_char = msg_send![desc, UTF8String];
        if !text.is_null() { eprintln!("Core ML: {}", CStr::from_ptr(text).to_string_lossy()); }
    }
    Err(AccelError::InvalidResource)
}

pub(crate) fn compile(path: &Path) -> AccelResult<PathBuf> {
    // SAFETY: synchronous Core ML call, valid NSError storage. Copy the file
    // system representation before draining the pool that owns the URL.
    autoreleasepool(|| unsafe {
        let mut error: Id = ptr::null_mut();
        let package = url(path)?;
        let result: Id = msg_send![class!(MLModel), compileModelAtURL:package error:&mut error];
        let compiled = checked(result, error)?;
        let bytes: *const c_char = msg_send![compiled, fileSystemRepresentation];
        if bytes.is_null() { return Err(AccelError::InvalidResource) }
        Ok(PathBuf::from(std::ffi::OsStr::from_bytes(CStr::from_ptr(bytes).to_bytes())))
    })
}

unsafe fn dimensions(shape: &[usize]) -> Id {
    // SAFETY: NSArray retains each autoreleased NSNumber until the pool drains.
    let dims: Id = msg_send![class!(NSMutableArray), array];
    for &d in shape {
        let n: Id = msg_send![class!(NSNumber), numberWithUnsignedInteger:d];
        let _: () = msg_send![dims, addObject:n];
    }
    dims
}

impl Array {
    pub fn new(spec: &TensorSpec) -> AccelResult<Self> {
        let half = spec.encoding == StorageEncoding::F16;
        let bytes = crate::mil::validate_tensor(spec)?;
        let count = bytes / if half { 2 } else { 4 };
        // SAFETY: backend validated dense dimensions, encoding and byte size.
        // Each successful init gives StrongPtr one owned reference.
        autoreleasepool(|| unsafe {
            if let Some(layout) = crate::PixelBufferIo::layout(spec) {
                if let Some(obj) = iosurface::create(layout, &spec.shape) {
                    return Ok(Self { obj, half, count, pixel: true });
                }
            }
            let mut error: Id = ptr::null_mut();
            let array: Id = msg_send![class!(MLMultiArray), alloc];
            let dtype = if half { 0x10010isize } else { 0x10020 };
            let obj: Id = msg_send![array, initWithShape:dimensions(&spec.shape) dataType:dtype error:&mut error];
            let obj = StrongPtr::new(checked(obj, error)?);
            let dst: *mut u8 = msg_send![*obj, dataPointer];
            if dst.is_null() { return Err(AccelError::InvalidResource) }
            ptr::write_bytes(dst, 0, bytes);
            Ok(Self { obj, half, count, pixel: false })
        })
    }

    pub fn is_pixel_buffer(&self) -> bool { self.pixel }

    fn access<T: 'static>(&self, len: usize, copy: impl FnOnce(*mut T)) -> AccelResult<()> {
        use std::any::TypeId;
        if self.count != len { return Err(AccelError::InvalidShape) }
        let wanted = if self.half { TypeId::of::<u16>() } else { TypeId::of::<f32>() };
        if TypeId::of::<T>() != wanted { return Err(AccelError::InvalidLayout) }
        // SAFETY: worker has exclusive idle access. Both allocation paths
        // supply dense, initialized storage. Keep the CV lock for the copy.
        autoreleasepool(|| unsafe {
            let lock;
            let data: *mut u8 = if self.pixel {
                lock = iosurface::Locked::array(*self.obj)?;
                lock.base()
            } else {
                msg_send![*self.obj, dataPointer]
            };
            if data.is_null() || !data.cast::<T>().is_aligned() { return Err(AccelError::InvalidLayout) }
            copy(data.cast());
            Ok(())
        })
    }

    pub fn write<T: Copy + 'static>(&mut self, data: &[T]) -> AccelResult<()> {
        // SAFETY: access checks the exact count and scalar type. No Rust
        // slice of the backing allocation is exposed to the caller.
        self.access(data.len(), |dst| unsafe {
            ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len());
        })
    }

    pub fn read<T: Copy + Default + 'static>(&self) -> AccelResult<Vec<T>> {
        let mut data = vec![T::default(); self.count];
        // SAFETY: the initialized, typed source and fresh Vec are disjoint.
        self.access(self.count, |src| unsafe {
            ptr::copy_nonoverlapping(src, data.as_mut_ptr(), data.len());
        })?;
        Ok(data)
    }
}

impl Model {
    pub fn load(path: &Path, units: ComputeUnits) -> AccelResult<Self> {
        // SAFETY: configuration is +1, URL lives through the synchronous
        // load. Retain the autoreleased model for the worker's plan table.
        autoreleasepool(|| unsafe {
            let mut error: Id = ptr::null_mut();
            let config = StrongPtr::new(msg_send![class!(MLModelConfiguration), new]);
            let _: () = msg_send![*config, setComputeUnits:units as isize];
            let file = url(path)?;
            let model: Id = msg_send![class!(MLModel), modelWithContentsOfURL:file configuration:*config error:&mut error];
            Ok(Self(StrongPtr::retain(checked(model, error)?)))
        })
    }

    pub fn predict(&self, inputs: &[Array], outputs: &[Array]) -> AccelResult<()> {
        // SAFETY: provider and options retain the dictionaries. The worker
        // holds all arrays, without aliases to writable storage, until return.
        autoreleasepool(|| unsafe {
            let mut error: Id = ptr::null_mut();
            let dict: Id = msg_send![class!(NSMutableDictionary), dictionary];
            for (i, array) in inputs.iter().enumerate() {
                let key = string(format!("v{i}").as_bytes())?;
                let value: Id = msg_send![class!(MLFeatureValue), featureValueWithMultiArray:*array.obj];
                let _: () = msg_send![dict, setObject:value forKey:key];
            }
            let provider: Id = msg_send![class!(MLDictionaryFeatureProvider), alloc];
            let obj: Id = msg_send![provider, initWithDictionary:dict error:&mut error];
            let provider = StrongPtr::new(checked(obj, error)?);
            let backings: Id = msg_send![class!(NSMutableDictionary), dictionary];
            let options = StrongPtr::new(msg_send![class!(MLPredictionOptions), new]);
            for (i, array) in outputs.iter().enumerate() {
                let key = string(format!("out{i}").as_bytes())?;
                let _: () = msg_send![backings, setObject:*array.obj forKey:key];
            }
            let _: () = msg_send![*options, setOutputBackings:backings];
            let obj: Id = msg_send![*self.0, predictionFromFeatures:*provider options:*options error:&mut error];
            let prediction = checked(obj, error)?;
            for (i, dst) in outputs.iter().enumerate() {
                let key = string(format!("out{i}").as_bytes())?;
                let feature: Id = msg_send![prediction, featureValueForName:key];
                if feature.is_null() { return Err(AccelError::InvalidResource) }
                let actual: Id = msg_send![feature, multiArrayValue];
                if actual != *dst.obj {
                    if actual.is_null() { return Err(AccelError::InvalidResource) }
                    let can_transfer: BOOL = msg_send![actual, respondsToSelector:sel!(transferToMultiArray:)];
                    if can_transfer == NO { return Err(AccelError::Unsupported(UnsupportedReason::Layout)) }
                    let shape: Id = msg_send![actual, shape];
                    let required: Id = msg_send![*dst.obj, shape];
                    let matches: BOOL = msg_send![shape, isEqualToArray:required];
                    if matches == NO { return Err(AccelError::InvalidShape) }
                    let _: () = msg_send![actual, transferToMultiArray:*dst.obj];
                }
            }
            Ok(())
        })
    }
}
