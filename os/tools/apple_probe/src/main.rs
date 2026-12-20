//! Clean-room 1-variable Apple Silicon macOS workload probe CLI (`apple-probe`).
//!
//! Invokes only public macOS frameworks (`Metal`, `VideoToolbox`, `CoreMedia`, `CoreVideo`,
//! `Foundation`) so an EL2 hypervisor (`apple_hv`) can capture minimal, deterministic single-variable
//! A/B hardware traces for AGX (`G13..G17`), `ave`, `avd`, and `scaler0` across M1–M5.

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("apple-probe requires macOS (Apple Silicon)");
    std::process::exit(1);
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{c_char, c_int, c_void, CStr, CString};
    use std::ptr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    type Id = *mut c_void;
    type Sel = *mut c_void;
    type Class = *mut c_void;
    type CFTypeRef = *const c_void;
    type CFStringRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CFAllocatorRef = *const c_void;
    type CVPixelBufferRef = *mut c_void;
    type CMSampleBufferRef = *mut c_void;
    type CMBlockBufferRef = *mut c_void;
    type CMFormatDescriptionRef = *const c_void;
    type VTCompressionSessionRef = *mut c_void;
    type VTDecompressionSessionRef = *mut c_void;
    type VTPixelTransferSessionRef = *mut c_void;
    type OSStatus = i32;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MTLSize {
        width: usize,
        height: usize,
        depth: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MTLOrigin {
        x: usize,
        y: usize,
        z: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MTLRegion {
        origin: MTLOrigin,
        size: MTLSize,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct MTLClearColor {
        red: f64,
        green: f64,
        blue: f64,
        alpha: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CMTime {
        value: i64,
        timescale: i32,
        flags: u32,
        epoch: i64,
    }

    #[repr(C)]
    struct VTDecompressionOutputCallbackRecord {
        callback: extern "C" fn(*mut c_void, *mut c_void, OSStatus, u32, CVPixelBufferRef, CMTime, CMTime),
        refcon: *mut c_void,
    }

    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> Class;
        fn sel_registerName(name: *const c_char) -> Sel;
        fn objc_msgSend();
    }

    #[link(name = "Metal", kind = "framework")]
    extern "C" {
        fn MTLCreateSystemDefaultDevice() -> Id;
    }

    #[link(name = "Foundation", kind = "framework")]
    extern "C" {}

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFAllocatorDefault: CFAllocatorRef;
        static kCFBooleanTrue: CFTypeRef;
        static kCFTypeDictionaryKeyCallBacks: c_void;
        static kCFTypeDictionaryValueCallBacks: c_void;
        fn CFDictionaryCreate(
            allocator: CFAllocatorRef,
            keys: *const *const c_void,
            values: *const *const c_void,
            num_values: isize,
            key_cb: *const c_void,
            val_cb: *const c_void,
        ) -> CFDictionaryRef;
        fn CFRelease(cf: CFTypeRef);
        fn CFNumberCreate(allocator: CFAllocatorRef, the_type: isize, value_ptr: *const c_void) -> CFTypeRef;
    }

    #[link(name = "CoreVideo", kind = "framework")]
    extern "C" {
        static kCVPixelBufferIOSurfacePropertiesKey: CFStringRef;
        fn CVPixelBufferCreate(
            allocator: CFAllocatorRef,
            width: usize,
            height: usize,
            pixel_format: u32,
            attrs: CFDictionaryRef,
            out: *mut CVPixelBufferRef,
        ) -> i32;
        fn CVPixelBufferLockBaseAddress(buf: CVPixelBufferRef, flags: u64) -> i32;
        fn CVPixelBufferUnlockBaseAddress(buf: CVPixelBufferRef, flags: u64) -> i32;
        fn CVPixelBufferGetBaseAddress(buf: CVPixelBufferRef) -> *mut u8;
        fn CVPixelBufferGetBaseAddressOfPlane(buf: CVPixelBufferRef, plane: usize) -> *mut u8;
        fn CVPixelBufferGetBytesPerRow(buf: CVPixelBufferRef) -> usize;
        fn CVPixelBufferGetBytesPerRowOfPlane(buf: CVPixelBufferRef, plane: usize) -> usize;
        fn CVPixelBufferGetHeightOfPlane(buf: CVPixelBufferRef, plane: usize) -> usize;
        fn CVPixelBufferRelease(buf: CVPixelBufferRef);
    }

    #[link(name = "CoreMedia", kind = "framework")]
    extern "C" {
        fn CMSampleBufferGetDataBuffer(sbuf: CMSampleBufferRef) -> CMBlockBufferRef;
        fn CMSampleBufferGetFormatDescription(sbuf: CMSampleBufferRef) -> CMFormatDescriptionRef;
        fn CMBlockBufferGetDataLength(bbuf: CMBlockBufferRef) -> usize;
        fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    }

    #[link(name = "VideoToolbox", kind = "framework")]
    extern "C" {
        static kVTCompressionPropertyKey_RealTime: CFStringRef;
        static kVTCompressionPropertyKey_AllowFrameReordering: CFStringRef;
        static kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder: CFStringRef;
        static kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder: CFStringRef;
        fn VTCompressionSessionCreate(
            allocator: CFAllocatorRef,
            width: i32,
            height: i32,
            codec_type: u32,
            encoder_spec: CFDictionaryRef,
            source_attrs: CFDictionaryRef,
            compressed_alloc: CFAllocatorRef,
            output_cb: extern "C" fn(*mut c_void, *mut c_void, OSStatus, u32, CMSampleBufferRef),
            output_refcon: *mut c_void,
            session_out: *mut VTCompressionSessionRef,
        ) -> OSStatus;
        fn VTSessionSetProperty(session: *mut c_void, key: CFStringRef, value: CFTypeRef) -> OSStatus;
        fn VTCompressionSessionPrepareToEncodeFrames(session: VTCompressionSessionRef) -> OSStatus;
        fn VTCompressionSessionEncodeFrame(
            session: VTCompressionSessionRef,
            image: CVPixelBufferRef,
            pts: CMTime,
            duration: CMTime,
            frame_props: CFDictionaryRef,
            source_refcon: *mut c_void,
            info_flags_out: *mut u32,
        ) -> OSStatus;
        fn VTCompressionSessionCompleteFrames(session: VTCompressionSessionRef, until_pts: CMTime) -> OSStatus;
        fn VTCompressionSessionInvalidate(session: VTCompressionSessionRef);
        fn VTDecompressionSessionCreate(
            allocator: CFAllocatorRef,
            format_desc: CMFormatDescriptionRef,
            decoder_spec: CFDictionaryRef,
            dest_attrs: CFDictionaryRef,
            output_cb: *const VTDecompressionOutputCallbackRecord,
            session_out: *mut VTDecompressionSessionRef,
        ) -> OSStatus;
        fn VTDecompressionSessionDecodeFrame(
            session: VTDecompressionSessionRef,
            sample_buf: CMSampleBufferRef,
            decode_flags: u32,
            source_refcon: *mut c_void,
            info_flags_out: *mut u32,
        ) -> OSStatus;
        fn VTDecompressionSessionWaitForAsynchronousFrames(session: VTDecompressionSessionRef) -> OSStatus;
        fn VTDecompressionSessionInvalidate(session: VTDecompressionSessionRef);
        fn VTPixelTransferSessionCreate(allocator: CFAllocatorRef, out: *mut VTPixelTransferSessionRef) -> OSStatus;
        fn VTPixelTransferSessionTransferImage(
            session: VTPixelTransferSessionRef,
            src: CVPixelBufferRef,
            dst: CVPixelBufferRef,
        ) -> OSStatus;
        fn VTPixelTransferSessionInvalidate(session: VTPixelTransferSessionRef);
    }

    fn sel(name: &str) -> Sel {
        let c = CString::new(name).unwrap();
        // SAFETY: valid NUL-terminated selector name.
        unsafe { sel_registerName(c.as_ptr()) }
    }

    fn cls(name: &str) -> Class {
        let c = CString::new(name).unwrap();
        // SAFETY: valid NUL-terminated class name.
        unsafe { objc_getClass(c.as_ptr()) }
    }

    unsafe fn msg0(obj: Id, s: &str) -> Id {
        let f: unsafe extern "C" fn(Id, Sel) -> Id = std::mem::transmute(objc_msgSend as *const ());
        f(obj, sel(s))
    }
    unsafe fn msg0_void(obj: Id, s: &str) {
        let f: unsafe extern "C" fn(Id, Sel) = std::mem::transmute(objc_msgSend as *const ());
        f(obj, sel(s));
    }
    unsafe fn msg0_ptr(obj: Id, s: &str) -> *mut c_void {
        let f: unsafe extern "C" fn(Id, Sel) -> *mut c_void = std::mem::transmute(objc_msgSend as *const ());
        f(obj, sel(s))
    }
    unsafe fn msg1_id(obj: Id, s: &str, a: Id) -> Id {
        let f: unsafe extern "C" fn(Id, Sel, Id) -> Id = std::mem::transmute(objc_msgSend as *const ());
        f(obj, sel(s), a)
    }
    unsafe fn msg1_void_id(obj: Id, s: &str, a: Id) {
        let f: unsafe extern "C" fn(Id, Sel, Id) = std::mem::transmute(objc_msgSend as *const ());
        f(obj, sel(s), a);
    }
    unsafe fn msg1_void_u64(obj: Id, s: &str, a: u64) {
        let f: unsafe extern "C" fn(Id, Sel, u64) = std::mem::transmute(objc_msgSend as *const ());
        f(obj, sel(s), a);
    }
    unsafe fn msg1_usize(obj: Id, s: &str, a: usize) -> Id {
        let f: unsafe extern "C" fn(Id, Sel, usize) -> Id = std::mem::transmute(objc_msgSend as *const ());
        f(obj, sel(s), a)
    }
    unsafe fn nsstring(text: &str) -> Id {
        let c = CString::new(text).unwrap();
        let f: unsafe extern "C" fn(Class, Sel, *const c_char) -> Id =
            std::mem::transmute(objc_msgSend as *const ());
        f(cls("NSString"), sel("stringWithUTF8String:"), c.as_ptr())
    }
    unsafe fn nsstring_to_rust(ns: Id) -> String {
        if ns.is_null() {
            return String::new();
        }
        let f: unsafe extern "C" fn(Id, Sel) -> *const c_char = std::mem::transmute(objc_msgSend as *const ());
        let p = f(ns, sel("UTF8String"));
        if p.is_null() {
            String::new()
        } else {
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }

    fn parse_hex_u32(s: &str) -> Result<u32, String> {
        let clean = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
        u32::from_str_radix(clean, 16).map_err(|e| format!("bad hex u32 `{s}`: {e}"))
    }

    fn parse_wh(s: &str) -> Result<(usize, usize), String> {
        let (a, b) = s.split_once('x').ok_or_else(|| format!("expected WxH, got `{s}`"))?;
        Ok((a.parse().map_err(|e| format!("{e}"))?, b.parse().map_err(|e| format!("{e}"))?))
    }

    fn compile_metal_library(dev: Id, source: &str) -> Result<Id, String> {
        unsafe {
            let src = nsstring(source);
            let mut err: Id = ptr::null_mut();
            let f: unsafe extern "C" fn(Id, Sel, Id, Id, *mut Id) -> Id =
                std::mem::transmute(objc_msgSend as *const ());
            let lib = f(dev, sel("newLibraryWithSource:options:error:"), src, ptr::null_mut(), &mut err);
            if lib.is_null() {
                let msg = if !err.is_null() {
                    nsstring_to_rust(msg0(err, "localizedDescription"))
                } else {
                    "unknown Metal compile error".into()
                };
                return Err(msg);
            }
            Ok(lib)
        }
    }

    fn cmd_info() -> Result<(), String> {
        unsafe {
            let dev = MTLCreateSystemDefaultDevice();
            if dev.is_null() {
                return Err("MTLCreateSystemDefaultDevice returned null".into());
            }
            let name = nsstring_to_rust(msg0(dev, "name"));
            println!("metal_device={name}");
        }
        Ok(())
    }

    fn cmd_metal_compute(args: &[String]) -> Result<(), String> {
        let mut fill: u32 = 0x1122_3344;
        let mut grid_w: usize = 1;
        let mut grid_h: usize = 1;
        let mut iters: usize = 1;
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--fill" if i + 1 < args.len() => {
                    fill = parse_hex_u32(&args[i + 1])?;
                    i += 2;
                }
                "--grid" if i + 1 < args.len() => {
                    let (w, h) = parse_wh(&args[i + 1])?;
                    grid_w = w;
                    grid_h = h;
                    i += 2;
                }
                "--iters" if i + 1 < args.len() => {
                    iters = args[i + 1].parse().map_err(|e| format!("{e}"))?;
                    i += 2;
                }
                other => return Err(format!("unknown arg `{other}`")),
            }
        }

        const MSL: &str = r#"
            #include <metal_stdlib>
            using namespace metal;
            kernel void fill_u32(
                device uint *out [[buffer(0)]],
                constant uint &val [[buffer(1)]],
                uint2 gid [[thread_position_in_grid]],
                uint2 gsz [[threads_per_grid]]
            ) {
                out[gid.y * gsz.x + gid.x] = val;
            }
        "#;

        unsafe {
            let dev = MTLCreateSystemDefaultDevice();
            if dev.is_null() {
                return Err("no Metal device".into());
            }
            let lib = compile_metal_library(dev, MSL)?;
            let func = msg1_id(lib, "newFunctionWithName:", nsstring("fill_u32"));
            if func.is_null() {
                return Err("newFunctionWithName failed".into());
            }
            let mut err: Id = ptr::null_mut();
            let mk_pso: unsafe extern "C" fn(Id, Sel, Id, *mut Id) -> Id =
                std::mem::transmute(objc_msgSend as *const ());
            let pso = mk_pso(dev, sel("newComputePipelineStateWithFunction:error:"), func, &mut err);
            if pso.is_null() {
                return Err(format!("PSO failed: {}", nsstring_to_rust(msg0(err, "localizedDescription"))));
            }
            let queue = msg0(dev, "newCommandQueue");
            let count = (grid_w * grid_h).max(1);
            let buf_bytes = (count * 4).max(64);
            let mk_buf: unsafe extern "C" fn(Id, Sel, usize, u64) -> Id =
                std::mem::transmute(objc_msgSend as *const ());
            let out_buf = mk_buf(dev, sel("newBufferWithLength:options:"), buf_bytes, 0);
            let out_ptr = msg0_ptr(out_buf, "contents") as *mut u32;
            std::ptr::write_bytes(out_ptr, 0, count);

            let t0 = Instant::now();
            for _ in 0..iters {
                let cb = msg0(queue, "commandBuffer");
                let enc = msg0(cb, "computeCommandEncoder");
                msg1_void_id(enc, "setComputePipelineState:", pso);
                let set_buf: unsafe extern "C" fn(Id, Sel, Id, usize, usize) =
                    std::mem::transmute(objc_msgSend as *const ());
                set_buf(enc, sel("setBuffer:offset:atIndex:"), out_buf, 0, 0);
                let set_bytes: unsafe extern "C" fn(Id, Sel, *const c_void, usize, usize) =
                    std::mem::transmute(objc_msgSend as *const ());
                set_bytes(enc, sel("setBytes:length:atIndex:"), &fill as *const u32 as *const c_void, 4, 1);
                let dispatch: unsafe extern "C" fn(Id, Sel, MTLSize, MTLSize) =
                    std::mem::transmute(objc_msgSend as *const ());
                dispatch(
                    enc,
                    sel("dispatchThreads:threadsPerThreadgroup:"),
                    MTLSize { width: grid_w, height: grid_h, depth: 1 },
                    MTLSize { width: grid_w.min(16), height: grid_h.min(16), depth: 1 },
                );
                msg0_void(enc, "endEncoding");
                msg0_void(cb, "commit");
                msg0_void(cb, "waitUntilCompleted");
            }
            let dt = t0.elapsed().as_micros();
            let slice = std::slice::from_raw_parts(out_ptr, count);
            let ok = slice.iter().all(|&v| v == fill);
            println!(
                "metal-compute: grid={}x{} fill={:#010x} iters={} ok={} first={:#010x} elapsed={}us",
                grid_w, grid_h, fill, iters, ok, slice[0], dt
            );
            if !ok {
                return Err(format!("readback mismatch: expected {fill:#x}, got {:#x}", slice[0]));
            }
        }
        Ok(())
    }

    fn cmd_metal_clear(args: &[String]) -> Result<(), String> {
        let mut rgba: u32 = 0xff00_ff00; // AARRGGBB -> green
        let mut w: usize = 64;
        let mut h: usize = 64;
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--rgba" if i + 1 < args.len() => {
                    rgba = parse_hex_u32(&args[i + 1])?;
                    i += 2;
                }
                "--size" if i + 1 < args.len() => {
                    let (rw, rh) = parse_wh(&args[i + 1])?;
                    w = rw;
                    h = rh;
                    i += 2;
                }
                other => return Err(format!("unknown arg `{other}`")),
            }
        }
        let a = ((rgba >> 24) & 0xff) as f64 / 255.0;
        let r = ((rgba >> 16) & 0xff) as f64 / 255.0;
        let g = ((rgba >> 8) & 0xff) as f64 / 255.0;
        let b = (rgba & 0xff) as f64 / 255.0;

        unsafe {
            let dev = MTLCreateSystemDefaultDevice();
            if dev.is_null() {
                return Err("no Metal device".into());
            }
            let desc_fn: unsafe extern "C" fn(Class, Sel, u64, usize, usize, bool) -> Id =
                std::mem::transmute(objc_msgSend as *const ());
            // MTLPixelFormatBGRA8Unorm = 80
            let tdesc = desc_fn(
                cls("MTLTextureDescriptor"),
                sel("texture2DDescriptorWithPixelFormat:width:height:mipmapped:"),
                80,
                w,
                h,
                false,
            );
            // MTLTextureUsageRenderTarget (4) | ShaderRead (1)
            msg1_void_u64(tdesc, "setUsage:", 5);
            // MTLStorageModeShared = 0
            msg1_void_u64(tdesc, "setStorageMode:", 0);
            let tex = msg1_id(dev, "newTextureWithDescriptor:", tdesc);

            let rpd = msg0(cls("MTLRenderPassDescriptor"), "renderPassDescriptor");
            let cas = msg0(rpd, "colorAttachments");
            let ca0 = msg1_usize(cas, "objectAtIndexedSubscript:", 0);
            msg1_void_id(ca0, "setTexture:", tex);
            msg1_void_u64(ca0, "setLoadAction:", 2); // MTLLoadActionClear
            msg1_void_u64(ca0, "setStoreAction:", 1); // MTLStoreActionStore
            let set_cc: unsafe extern "C" fn(Id, Sel, MTLClearColor) =
                std::mem::transmute(objc_msgSend as *const ());
            set_cc(ca0, sel("setClearColor:"), MTLClearColor { red: r, green: g, blue: b, alpha: a });

            let queue = msg0(dev, "newCommandQueue");
            let t0 = Instant::now();
            let cb = msg0(queue, "commandBuffer");
            let enc = msg1_id(cb, "renderCommandEncoderWithDescriptor:", rpd);
            msg0_void(enc, "endEncoding");
            msg0_void(cb, "commit");
            msg0_void(cb, "waitUntilCompleted");
            let dt = t0.elapsed().as_micros();

            let mut px = [0u8; 4];
            let get_bytes: unsafe extern "C" fn(Id, Sel, *mut c_void, usize, MTLRegion, usize) =
                std::mem::transmute(objc_msgSend as *const ());
            get_bytes(
                tex,
                sel("getBytes:bytesPerRow:fromRegion:mipmapLevel:"),
                px.as_mut_ptr() as *mut c_void,
                w * 4,
                MTLRegion { origin: MTLOrigin { x: 0, y: 0, z: 0 }, size: MTLSize { width: 1, height: 1, depth: 1 } },
                0,
            );
            println!(
                "metal-clear: {}x{} rgba={:#010x} pixel_bgra=[{:#04x},{:#04x},{:#04x},{:#04x}] elapsed={}us",
                w, h, rgba, px[0], px[1], px[2], px[3], dt
            );
        }
        Ok(())
    }

    fn make_iosurface_nv12_buffer(w: usize, h: usize, y_val: u8, uv_val: u8) -> Result<CVPixelBufferRef, String> {
        unsafe {
            let empty_dict = CFDictionaryCreate(
                kCFAllocatorDefault,
                ptr::null(),
                ptr::null(),
                0,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            let keys = [kCVPixelBufferIOSurfacePropertiesKey as *const c_void];
            let vals = [empty_dict as *const c_void];
            let attrs = CFDictionaryCreate(
                kCFAllocatorDefault,
                keys.as_ptr(),
                vals.as_ptr(),
                1,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            let mut pb: CVPixelBufferRef = ptr::null_mut();
            // '420v' = 0x34323076 (NV12 video-range)
            let st = CVPixelBufferCreate(kCFAllocatorDefault, w, h, 0x3432_3076, attrs, &mut pb);
            CFRelease(attrs);
            CFRelease(empty_dict);
            if st != 0 || pb.is_null() {
                return Err(format!("CVPixelBufferCreate NV12 failed: {st}"));
            }
            CVPixelBufferLockBaseAddress(pb, 0);
            let y_ptr = CVPixelBufferGetBaseAddressOfPlane(pb, 0);
            let y_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
            let y_h = CVPixelBufferGetHeightOfPlane(pb, 0);
            ptr::write_bytes(y_ptr, y_val, y_stride * y_h);
            let uv_ptr = CVPixelBufferGetBaseAddressOfPlane(pb, 1);
            let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);
            let uv_h = CVPixelBufferGetHeightOfPlane(pb, 1);
            ptr::write_bytes(uv_ptr, uv_val, uv_stride * uv_h);
            CVPixelBufferUnlockBaseAddress(pb, 0);
            Ok(pb)
        }
    }

    struct EncCapture {
        frames: AtomicUsize,
        total_bytes: AtomicUsize,
        saved_sample: std::sync::Mutex<Option<usize>>, // retained CMSampleBufferRef as usize
    }

    extern "C" fn vt_enc_cb(
        refcon: *mut c_void,
        _src_refcon: *mut c_void,
        status: OSStatus,
        _flags: u32,
        sbuf: CMSampleBufferRef,
    ) {
        if status != 0 || sbuf.is_null() || refcon.is_null() {
            return;
        }
        unsafe {
            let cap = &*(refcon as *const EncCapture);
            let bbuf = CMSampleBufferGetDataBuffer(sbuf);
            let len = if bbuf.is_null() { 0 } else { CMBlockBufferGetDataLength(bbuf) };
            cap.frames.fetch_add(1, Ordering::Relaxed);
            cap.total_bytes.fetch_add(len, Ordering::Relaxed);
            if let Ok(mut guard) = cap.saved_sample.lock() {
                if guard.is_none() {
                    CFRetain(sbuf as CFTypeRef);
                    *guard = Some(sbuf as usize);
                }
            }
        }
    }

    extern "C" fn vt_dec_cb(
        refcon: *mut c_void,
        _src_refcon: *mut c_void,
        status: OSStatus,
        _flags: u32,
        image: CVPixelBufferRef,
        _pts: CMTime,
        _dur: CMTime,
    ) {
        if status == 0 && !image.is_null() && !refcon.is_null() {
            unsafe {
                let count = &*(refcon as *const AtomicUsize);
                count.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn cmd_vt_codec(args: &[String], also_decode: bool) -> Result<(), String> {
        let mut codec = "h264";
        let mut w: usize = 128;
        let mut h: usize = 128;
        let mut frames: usize = 2;
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--codec" if i + 1 < args.len() => {
                    codec = args[i + 1].as_str();
                    i += 2;
                }
                "--size" if i + 1 < args.len() => {
                    let (rw, rh) = parse_wh(&args[i + 1])?;
                    w = rw;
                    h = rh;
                    i += 2;
                }
                "--frames" if i + 1 < args.len() => {
                    frames = args[i + 1].parse().map_err(|e| format!("{e}"))?;
                    i += 2;
                }
                other => return Err(format!("unknown arg `{other}`")),
            }
        }
        let fourcc: u32 = match codec {
            "h264" | "avc" => 0x6176_6331, // 'avc1'
            "hevc" | "h265" => 0x6876_6331, // 'hvc1'
            other => return Err(format!("unsupported codec `{other}` (use h264|hevc)")),
        };

        let cap = Box::new(EncCapture {
            frames: AtomicUsize::new(0),
            total_bytes: AtomicUsize::new(0),
            saved_sample: std::sync::Mutex::new(None),
        });
        let cap_ptr = (&*cap as *const EncCapture) as *mut c_void;

        unsafe {
            let keys = [kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder as *const c_void];
            let vals = [kCFBooleanTrue];
            let enc_spec = CFDictionaryCreate(
                kCFAllocatorDefault,
                keys.as_ptr(),
                vals.as_ptr(),
                1,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            let mut session: VTCompressionSessionRef = ptr::null_mut();
            let st = VTCompressionSessionCreate(
                kCFAllocatorDefault,
                w as i32,
                h as i32,
                fourcc,
                enc_spec,
                ptr::null(),
                kCFAllocatorDefault,
                vt_enc_cb,
                cap_ptr,
                &mut session,
            );
            CFRelease(enc_spec);
            if st != 0 || session.is_null() {
                return Err(format!("VTCompressionSessionCreate failed: {st}"));
            }
            let _ = VTSessionSetProperty(session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
            let zero: c_int = 0;
            let cf_false = CFNumberCreate(kCFAllocatorDefault, 9 /* kCFNumberIntType */, &zero as *const c_int as *const c_void);
            let _ = VTSessionSetProperty(session, kVTCompressionPropertyKey_AllowFrameReordering, cf_false);
            CFRelease(cf_false);
            VTCompressionSessionPrepareToEncodeFrames(session);

            let t0 = Instant::now();
            for fidx in 0..frames {
                let pb = make_iosurface_nv12_buffer(w, h, 80 + (fidx as u8).wrapping_mul(20), 128)?;
                let pts = CMTime { value: fidx as i64, timescale: 60, flags: 1, epoch: 0 };
                let dur = CMTime { value: 1, timescale: 60, flags: 1, epoch: 0 };
                let st = VTCompressionSessionEncodeFrame(session, pb, pts, dur, ptr::null(), ptr::null_mut(), ptr::null_mut());
                CVPixelBufferRelease(pb);
                if st != 0 {
                    VTCompressionSessionInvalidate(session);
                    return Err(format!("VTCompressionSessionEncodeFrame failed: {st}"));
                }
            }
            let invalid = CMTime { value: 0, timescale: 0, flags: 0, epoch: 0 };
            VTCompressionSessionCompleteFrames(session, invalid);
            let dt_enc = t0.elapsed().as_micros();
            VTCompressionSessionInvalidate(session);
            CFRelease(session as CFTypeRef);

            println!(
                "vt-encode: codec={codec} {}x{} frames={} encoded_bytes={} elapsed={}us",
                w,
                h,
                cap.frames.load(Ordering::Relaxed),
                cap.total_bytes.load(Ordering::Relaxed),
                dt_enc
            );

            if also_decode {
                let sbuf_opt = *cap.saved_sample.lock().unwrap();
                let Some(sbuf_raw) = sbuf_opt else {
                    return Err("no encoded sample captured for decode".into());
                };
                let sbuf = sbuf_raw as CMSampleBufferRef;
                let fmt = CMSampleBufferGetFormatDescription(sbuf);
                let dkeys = [kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder as *const c_void];
                let dvals = [kCFBooleanTrue];
                let dec_spec = CFDictionaryCreate(
                    kCFAllocatorDefault,
                    dkeys.as_ptr(),
                    dvals.as_ptr(),
                    1,
                    &kCFTypeDictionaryKeyCallBacks,
                    &kCFTypeDictionaryValueCallBacks,
                );
                let decoded = AtomicUsize::new(0);
                let cb_rec = VTDecompressionOutputCallbackRecord {
                    callback: vt_dec_cb,
                    refcon: (&decoded as *const AtomicUsize) as *mut c_void,
                };
                let mut dsession: VTDecompressionSessionRef = ptr::null_mut();
                let st = VTDecompressionSessionCreate(
                    kCFAllocatorDefault,
                    fmt,
                    dec_spec,
                    ptr::null(),
                    &cb_rec,
                    &mut dsession,
                );
                CFRelease(dec_spec);
                if st != 0 || dsession.is_null() {
                    CFRelease(sbuf as CFTypeRef);
                    return Err(format!("VTDecompressionSessionCreate failed: {st}"));
                }
                let t1 = Instant::now();
                let st = VTDecompressionSessionDecodeFrame(dsession, sbuf, 0, ptr::null_mut(), ptr::null_mut());
                VTDecompressionSessionWaitForAsynchronousFrames(dsession);
                let dt_dec = t1.elapsed().as_micros();
                VTDecompressionSessionInvalidate(dsession);
                CFRelease(dsession as CFTypeRef);
                CFRelease(sbuf as CFTypeRef);
                if st != 0 {
                    return Err(format!("VTDecompressionSessionDecodeFrame failed: {st}"));
                }
                println!(
                    "vt-decode: codec={codec} {}x{} decoded_frames={} elapsed={}us",
                    w,
                    h,
                    decoded.load(Ordering::Relaxed),
                    dt_dec
                );
            } else if let Some(sbuf_raw) = *cap.saved_sample.lock().unwrap() {
                CFRelease(sbuf_raw as CFTypeRef);
            }
        }
        Ok(())
    }

    fn cmd_scaler_csc(args: &[String]) -> Result<(), String> {
        let mut w: usize = 128;
        let mut h: usize = 128;
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--size" if i + 1 < args.len() => {
                    let (rw, rh) = parse_wh(&args[i + 1])?;
                    w = rw;
                    h = rh;
                    i += 2;
                }
                other => return Err(format!("unknown arg `{other}`")),
            }
        }
        unsafe {
            let empty_dict = CFDictionaryCreate(
                kCFAllocatorDefault,
                ptr::null(),
                ptr::null(),
                0,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            let keys = [kCVPixelBufferIOSurfacePropertiesKey as *const c_void];
            let vals = [empty_dict as *const c_void];
            let attrs = CFDictionaryCreate(
                kCFAllocatorDefault,
                keys.as_ptr(),
                vals.as_ptr(),
                1,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            );
            let mut src: CVPixelBufferRef = ptr::null_mut();
            // 'BGRA' = 0x42475241
            let st = CVPixelBufferCreate(kCFAllocatorDefault, w, h, 0x4247_5241, attrs, &mut src);
            CFRelease(attrs);
            CFRelease(empty_dict);
            if st != 0 || src.is_null() {
                return Err(format!("CVPixelBufferCreate BGRA failed: {st}"));
            }
            CVPixelBufferLockBaseAddress(src, 0);
            let p = CVPixelBufferGetBaseAddress(src);
            let stride = CVPixelBufferGetBytesPerRow(src);
            ptr::write_bytes(p, 0x7f, stride * h);
            CVPixelBufferUnlockBaseAddress(src, 0);

            let dst = make_iosurface_nv12_buffer(w, h, 0, 0)?;
            let mut xfer: VTPixelTransferSessionRef = ptr::null_mut();
            let st = VTPixelTransferSessionCreate(kCFAllocatorDefault, &mut xfer);
            if st != 0 || xfer.is_null() {
                CVPixelBufferRelease(src);
                CVPixelBufferRelease(dst);
                return Err(format!("VTPixelTransferSessionCreate failed: {st}"));
            }
            let t0 = Instant::now();
            let st = VTPixelTransferSessionTransferImage(xfer, src, dst);
            let dt = t0.elapsed().as_micros();
            VTPixelTransferSessionInvalidate(xfer);
            CFRelease(xfer as CFTypeRef);
            CVPixelBufferRelease(src);
            CVPixelBufferRelease(dst);
            if st != 0 {
                return Err(format!("VTPixelTransferSessionTransferImage failed: {st}"));
            }
            println!("scaler-csc: BGRA->NV12 {}x{} ok elapsed={}us", w, h, dt);
        }
        Ok(())
    }

    pub fn run() -> Result<(), String> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let Some((cmd, rest)) = args.split_first() else {
            return Err("usage: apple-probe info | metal-compute [--fill 0xHEX] [--grid WxH] [--iters N] \
                        | metal-clear [--rgba 0xAARRGGBB] [--size WxH] \
                        | vt-encode [--codec h264|hevc] [--size WxH] [--frames N] \
                        | vt-decode [--codec h264|hevc] [--size WxH] \
                        | scaler-csc [--size WxH]".into());
        };
        match cmd.as_str() {
            "info" => cmd_info(),
            "metal-compute" => cmd_metal_compute(rest),
            "metal-clear" => cmd_metal_clear(rest),
            "vt-encode" => cmd_vt_codec(rest, false),
            "vt-decode" => cmd_vt_codec(rest, true),
            "scaler-csc" => cmd_scaler_csc(rest),
            other => Err(format!("unknown subcommand `{other}`")),
        }
    }
}

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    match macos::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("apple-probe: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}
