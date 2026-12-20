#![forbid(unsafe_code)]

//! `GPUQueue`: `submit`, zero-copy `writeBuffer`, `writeTexture`, `copyExternalImageToTexture`
//! (with CORS origin-clean `SecurityError` check), and `onSubmittedWorkDone`.

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue};
use makepad_web_types::{
    GpuBufferUsage, GpuCommand, GpuError, GpuTexDataLayout, GpuTextureAspect, GpuTextureFormat,
    GpuTextureUsage, GpuTextureWriteDst,
};

use crate::adapter_device::{poll_single_device, record_gpu_error};
use crate::helpers::{
    label_accessor, arg, buffer_source_element_size, collect_sequence, method, opt_bool,
    opt_u32_opt, opt_u64, prop, resolved_promise, throw_dom_exception, to_u64_enforced,
    with_state, Capability,
};
use crate::parse::{parse_extent_3d, parse_origin, parse_texture_copy, TextureCopy};
use crate::resources::TextureBacking;
use crate::{ExternalImageData, HostClass, WebGpuHostState};

pub(crate) fn install(vm: &mut Vm, state: &mut WebGpuHostState) {
    let qp = state.proto(HostClass::GpuQueue);
    label_accessor!(vm, state, GpuQueue, devices.queue_label);
    method(vm, qp, "submit", 1, queue_submit);
    method(vm, qp, "writeBuffer", 3, queue_write_buffer);
    method(vm, qp, "writeTexture", 4, queue_write_texture);
    method(vm, qp, "copyExternalImageToTexture", 3, queue_copy_external_image_to_texture);
    method(vm, qp, "onSubmittedWorkDone", 0, queue_on_submitted_work_done);
}

// Argument errors throw synchronously. Validation and backend errors go through
// device error scopes after releasing the VM and host state borrows.
enum QueueError {
    Type(&'static str),
    Range(&'static str),
    Device(GpuError),
}

impl From<GpuError> for QueueError {
    fn from(error: GpuError) -> Self {
        Self::Device(error)
    }
}

fn validation(message: impl Into<String>) -> QueueError {
    QueueError::Device(GpuError::Validation(message.into()))
}

fn enqueue(
    cx: &mut JsContext<'_>, dev_id: u64,
    action: impl FnOnce(&Vm, &mut WebGpuHostState) -> Result<(), QueueError>,
) -> JsResult<()> {
    match with_state(cx, |vm, s| Ok(action(vm, s)))? {
        Ok(()) => Ok(()),
        Err(QueueError::Type(msg)) => Err(cx.vm.type_error(msg)),
        Err(QueueError::Range(msg)) => Err(cx.vm.range_error(msg)),
        Err(QueueError::Device(error)) => record_gpu_error(cx, dev_id, error),
    }
}

fn queue_submit(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let dev_id = HostClass::GpuQueue.receiver(cx, this)?;
    let items = collect_sequence(cx, arg(args, 0))?;
    let mut cb_ids = Vec::with_capacity(items.len());
    for item in items {
        let id = HostClass::GpuCommandBuffer.receiver(cx, item)?;
        cb_ids.push(id);
    }

    enqueue(cx, dev_id, |_, s| {
        let mut cmds = Vec::new();
        for cb_id in cb_ids {
            let cb = s.command_buffers.get_mut(&cb_id).ok_or_else(|| validation("Unknown GPUCommandBuffer"))?;
            if cb.device_id != dev_id || !cb.valid || cb.used {
                return Err(validation("GPUCommandBuffer is invalid, already submitted, or wrong device"));
            }
            cb.used = true;
            cmds.extend(std::mem::take(&mut cb.commands));
        }
        let dev = s.device_mut(dev_id)?;
        let fence_id = dev.next_fence_id;
        dev.next_fence_id += 1;
        cmds.push(GpuCommand::SignalFence(fence_id));
        dev.backend.submit(&cmds)?;
        dev.last_submitted_fence = fence_id;
        Ok(())
    })?;
    poll_single_device(cx, dev_id)?;
    Ok(JsValue::UNDEFINED)
}

fn queue_write_buffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let dev_id = HostClass::GpuQueue.receiver(cx, this)?;
    let buf_id = HostClass::GpuBuffer.receiver(cx, arg(args, 0))?;
    let buf_off = to_u64_enforced(cx, arg(args, 1), "bufferOffset")?;
    let data_v = arg(args, 2);
    let data_off_v = arg(args, 3);
    let size_v = arg(args, 4);

    let elem_size = buffer_source_element_size(cx.vm, data_v)
        .ok_or_else(|| cx.vm.type_error("writeBuffer data must be an attached BufferSource"))?;
    let data_offset = if data_off_v.is_undefined() { 0 } else { to_u64_enforced(cx, data_off_v, "dataOffset")? };
    let size_opt = if size_v.is_undefined() { None } else { Some(to_u64_enforced(cx, size_v, "size")?) };

    let byte_off = (data_offset as usize)
        .checked_mul(elem_size)
        .ok_or_else(|| cx.vm.range_error("dataOffset overflow"))?;
    let byte_len = match size_opt {
        Some(sz) => Some((sz as usize).checked_mul(elem_size).ok_or_else(|| cx.vm.range_error("size overflow"))?),
        None => None,
    };

    // Borrow the bytes once, after all argument conversions that could detach the buffer.
    enqueue(cx, dev_id, |vm, s| {
        let view = vm.as_bytes_view(data_v).ok_or(QueueError::Type("writeBuffer data buffer is detached"))?;
        if byte_off > view.len() {
            return Err(QueueError::Range("writeBuffer dataOffset out of bounds"));
        }
        let len = byte_len.unwrap_or(view.len() - byte_off);
        let end = byte_off.checked_add(len).ok_or(QueueError::Range("writeBuffer size overflow"))?;
        let slice = view.get(byte_off..end).ok_or(QueueError::Range("writeBuffer size exceeds data length"))?;
        let b = s.buffers.get(&buf_id).ok_or_else(|| validation("Unknown GPUBuffer"))?;
        if b.device_id != dev_id || b.destroyed {
            return Err(validation("GPUBuffer destroyed or wrong device"));
        }
        if !b.usage.contains(GpuBufferUsage::COPY_DST) {
            return Err(validation("GPUBuffer lacks COPY_DST usage"));
        }
        if buf_off % 4 != 0 || slice.len() % 4 != 0 {
            return Err(validation("writeBuffer offset and byte size must be multiples of 4"));
        }
        if buf_off.checked_add(slice.len() as u64).is_none_or(|e| e > b.size) {
            return Err(validation("writeBuffer range exceeds GPUBuffer size"));
        }
        let bid = b.backend_id.ok_or_else(|| validation("Invalid GPUBuffer"))?;
        let dev = s.device_mut(dev_id)?;
        dev.backend.write_buffer(bid, buf_off, slice)?;
        Ok(())
    })?;
    Ok(JsValue::UNDEFINED)
}

fn queue_write_texture(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let dev_id = HostClass::GpuQueue.receiver(cx, this)?;
    let dst_v = arg(args, 0);
    let data_v = arg(args, 1);
    let layout_v = arg(args, 2);
    let size_v = arg(args, 3);

    let TextureCopy { tex_id, mip_level, origin, aspect, .. } = parse_texture_copy(cx, dst_v)?;
    let offset = opt_u64(cx, layout_v, "offset", 0)?;
    let bytes_per_row = opt_u32_opt(cx, layout_v, "bytesPerRow")?;
    let rows_per_image = opt_u32_opt(cx, layout_v, "rowsPerImage")?;
    let [width, height, depth] = parse_extent_3d(cx, size_v)?;

    enqueue(cx, dev_id, |vm, s| {
        let bytes = vm.as_bytes_view(data_v).ok_or(QueueError::Type("writeTexture data must be an attached BufferSource"))?;
        if (offset as usize) > bytes.len() {
            return Err(QueueError::Range("writeTexture layout.offset exceeds data length"));
        }
        let t = s.textures.get(&tex_id).ok_or_else(|| validation("Unknown GPUTexture"))?;
        if t.device_id != dev_id || t.destroyed || !t.usage.contains(GpuTextureUsage::COPY_DST) {
            return Err(validation("GPUTexture destroyed, wrong device, or lacks COPY_DST usage"));
        }
        if t.format.has_depth() && t.format.has_stencil() && aspect == GpuTextureAspect::All {
            return Err(validation("writeTexture requires depth-only or stencil-only aspect for combined depth-stencil formats"));
        }
        let TextureBacking::DeviceTexture(tid) = t.backing else {
            return Err(validation("writeTexture cannot target a swapchain canvas surface directly"));
        };
        let dev = s.device_mut(dev_id)?;
        let dst = GpuTextureWriteDst { texture: tid, mip_level, origin, aspect };
        let layout = GpuTexDataLayout {
            offset,
            bytes_per_row,
            rows_per_image,
            width,
            height,
            depth_or_array_layers: depth,
            flip_y: false,
            premultiply_alpha: false,
        };
        dev.backend.write_texture(dst, bytes, layout)?;
        Ok(())
    })?;
    Ok(JsValue::UNDEFINED)
}

/// Own properties that may hold an image object's RGBA8 pixels, in lookup order.
const PIXEL_KEYS: [&str; 3] = ["data", "_mp_rgba", "rgba8"];

/// An `ImageBitmap`/`ImageData`-shaped source: numeric `width` and `height` with RGBA8 bytes
/// under one of [`PIXEL_KEYS`] (`Some(None)`: a bitmap whose pixels are gone, closed), or
/// (a closed bitmap) a `close` method and zero size. `None`: no such object.
fn image_from_object(cx: &mut JsContext<'_>, obj: JsValue) -> JsResult<Option<Option<ExternalImageData>>> {
    let (w_v, h_v) = (prop(cx, obj, "width")?, prop(cx, obj, "height")?);
    if !w_v.is_number() || !h_v.is_number() {
        return Ok(None);
    }
    let (width, height) = (cx.to_uint32(w_v)?, cx.to_uint32(h_v)?);
    let origin_clean = prop(cx, obj, "originClean")?.as_bool() != Some(false);
    let mut has_pixels = false;
    for key in PIXEL_KEYS {
        let v = prop(cx, obj, key)?;
        if v.is_nullish() {
            continue;
        }
        has_pixels = true;
        if let Some(b) = cx.vm.as_bytes_view(v) {
            return Ok(Some(Some(ExternalImageData { width, height, rgba8: b.to_vec(), origin_clean })));
        }
    }
    let close = prop(cx, obj, "close")?;
    let closed = has_pixels || (cx.vm.is_callable(close) && (width == 0 || height == 0));
    Ok(closed.then_some(None))
}

/// The pixels of a `copyExternalImageToTexture` source: the embedder's providers (DOM
/// sources, then `ImageBitmap`s), else a bitmap- or `ImageData`-shaped object. A tainted
/// source throws SecurityError, a closed or empty bitmap InvalidStateError, pixels shorter
/// than the source's size OperationError, anything else TypeError.
fn external_image(cx: &mut JsContext<'_>, source: JsValue) -> JsResult<ExternalImageData> {
    let provided = with_state(cx, |vm, s| {
        let ext = s.external_image_provider.as_mut().and_then(|p| p.resolve_external_image(vm, source));
        Ok(ext.or_else(|| s.image_bitmap_provider.as_mut().and_then(|p| p.resolve_image_bitmap(vm, source))))
    })?;
    let img = match provided {
        Some(img) => Some(img),
        None if source.is_object() => match image_from_object(cx, source)? {
            Some(img) => Some(img.unwrap_or(ExternalImageData { width: 0, height: 0, rgba8: Vec::new(), origin_clean: true })),
            None => None,
        },
        None => None,
    };
    let Some(img) = img else {
        return Err(cx.vm.type_error("Unsupported external image source for copyExternalImageToTexture"));
    };
    if !img.origin_clean {
        return Err(throw_dom_exception(cx.vm, "SecurityError", "Cannot copy cross-origin tainted image to WebGPU texture"));
    }
    if img.width == 0 || img.height == 0 {
        return Err(throw_dom_exception(cx.vm, "InvalidStateError", "copyExternalImageToTexture source is closed or empty"));
    }
    let need = (img.width as usize).checked_mul(img.height as usize).and_then(|n| n.checked_mul(4));
    if need.is_none_or(|n| img.rgba8.len() < n) {
        let msg = match need {
            Some(n) => format!("copyExternalImageToTexture source has {} bytes of pixels, {n} needed", img.rgba8.len()),
            None => "copyExternalImageToTexture source size overflows".to_string(),
        };
        return Err(throw_dom_exception(cx.vm, "OperationError", &msg));
    }
    Ok(img)
}

fn queue_copy_external_image_to_texture(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let dev_id = HostClass::GpuQueue.receiver(cx, this)?;
    let src_v = arg(args, 0);
    let dst_v = arg(args, 1);
    let size_v = arg(args, 2);

    let source_obj = prop(cx, src_v, "source")?;
    let src_origin_v = prop(cx, src_v, "origin")?;
    let src_origin = parse_origin::<2>(cx, src_origin_v)?;
    let flip_y = opt_bool(cx, src_v, "flipY", false)?;

    let TextureCopy { tex_id, mip_level, origin, aspect, .. } = parse_texture_copy(cx, dst_v)?;
    let premultiply_alpha = opt_bool(cx, dst_v, "premultipliedAlpha", false)?;
    let [copy_w, copy_h, copy_d] = parse_extent_3d(cx, size_v)?;

    let img = external_image(cx, source_obj)?;
    if src_origin[0].saturating_add(copy_w) > img.width || src_origin[1].saturating_add(copy_h) > img.height {
        return Err(throw_dom_exception(
            cx.vm,
            "OperationError",
            "copyExternalImageToTexture source rect exceeds image bounds",
        ));
    }

    // The source rect is within the image (checked above), so every row is in bounds.
    let row_bytes = (copy_w as usize) * 4;
    let src_stride = (img.width as usize) * 4;
    let mut cropped = Vec::with_capacity(row_bytes * copy_h as usize);
    for row in 0..copy_h as usize {
        let src_row = (src_origin[1] as usize + row) * src_stride + (src_origin[0] as usize) * 4;
        cropped.extend_from_slice(&img.rgba8[src_row..src_row + row_bytes]);
    }

    enqueue(cx, dev_id, |_, s| {
        let t = s.textures.get(&tex_id).ok_or_else(|| validation("Unknown GPUTexture"))?;
        if t.device_id != dev_id || t.destroyed || !t.usage.contains(GpuTextureUsage::COPY_DST) {
            return Err(validation("copyExternalImageToTexture target texture lacks COPY_DST or is invalid"));
        }
        let TextureBacking::DeviceTexture(tid) = t.backing else {
            return Err(validation("copyExternalImageToTexture target cannot be swapchain surface"));
        };
        if copy_d > 1 {
            return Err(validation(format!("copyExternalImageToTexture copySize.depthOrArrayLayers {copy_d} must be 1")));
        }
        if copy_w == 0 || copy_h == 0 || copy_d == 0 {
            return Ok(());
        }
        // The source is RGBA8; a BGRA destination takes its pixels with red and blue swapped.
        if matches!(t.format, GpuTextureFormat::Bgra8Unorm | GpuTextureFormat::Bgra8UnormSrgb) {
            for px in cropped.chunks_exact_mut(4) {
                px.swap(0, 2);
            }
        }
        let dev = s.device_mut(dev_id)?;
        let dst = GpuTextureWriteDst { texture: tid, mip_level, origin, aspect };
        let layout = GpuTexDataLayout {
            offset: 0,
            bytes_per_row: Some(row_bytes as u32),
            rows_per_image: Some(copy_h),
            width: copy_w,
            height: copy_h,
            depth_or_array_layers: 1,
            flip_y,
            premultiply_alpha,
        };
        dev.backend.write_texture(dst, &cropped, layout)?;
        Ok(())
    })?;
    Ok(JsValue::UNDEFINED)
}

fn queue_on_submitted_work_done(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let dev_id = HostClass::GpuQueue.receiver(cx, this)?;
    poll_single_device(cx, dev_id)?;
    let already_done = with_state(cx, |_, s| {
        let Some(dev) = s.devices.get(&dev_id) else { return Ok(true); };
        Ok(dev.destroyed || dev.lost_settled || dev.last_submitted_fence <= dev.last_completed_fence)
    })?;
    if already_done {
        return resolved_promise(cx, JsValue::UNDEFINED);
    }
    let cap = Capability::new(cx)?;
    cap.root(cx);
    with_state(cx, |_, s| {
        if let Some(dev) = s.devices.get_mut(&dev_id) {
            let target = dev.last_submitted_fence;
            dev.pending_work_done.push((target, cap));
        }
        Ok(())
    })?;
    Ok(JsValue::from_obj(cap.promise))
}
