#![forbid(unsafe_code)]

//! `GPUBuffer`: safe `mappedAtCreation`, `mapAsync`, `getMappedRange`, `unmap` (writes via
//! zero-copy `Vm::as_bytes_view` then detaches every mapped `ArrayBuffer`), and `destroy`.

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsValue, ObjId};
use makepad_web_types::{GpuBufferDesc, GpuBufferId, GpuBufferUsage, GpuError};

use crate::adapter_device::{record_device_error, record_gpu_error};
use crate::constants::{
    BUFFER_USAGE_ALL_KNOWN, BUFFER_USAGE_COPY_DST, BUFFER_USAGE_COPY_SRC, BUFFER_USAGE_MAP_READ,
    BUFFER_USAGE_MAP_WRITE, MAP_MODE_READ, MAP_MODE_WRITE,
};
use crate::helpers::{
    accessor, arg, dom_exception_val, enqueue_native_microtask, method, opt_bool, opt_label, prop,
    rejected_promise, throw_dom_exception, to_u64_enforced, with_state, Capability,
};
use crate::{GpuErrorKind, HostClass, WebGpuHostState};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BufferMapState {
    Unmapped,
    Pending,
    Mapped,
}

impl BufferMapState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Unmapped => "unmapped",
            Self::Pending => "pending",
            Self::Mapped => "mapped",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct MappedRangeRecord {
    pub offset: u64,
    pub size: u64,
    pub array_buffer: ObjId,
    pub writable: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PendingMap {
    pub cap: Capability,
    pub mode: u32,
    pub offset: u64,
    pub size: u64,
}

pub(crate) struct BufferState {
    pub device_id: u64,
    pub backend_id: Option<GpuBufferId>,
    pub size: u64,
    pub usage: GpuBufferUsage,
    pub label: String,
    pub map_state: BufferMapState,
    pub map_mode: u32,
    pub mapped_at_creation: bool,
    pub initial_mapped_at_creation: bool,
    pub mapped_range: (u64, u64),
    pub mapped_buffers: Vec<MappedRangeRecord>,
    pub pending_map: Option<PendingMap>,
    pub destroyed: bool,
}

impl BufferState {
    pub(crate) fn trace(&self, tr: &mut GcTracer<'_>) {
        for rec in &self.mapped_buffers {
            tr.mark_obj(rec.array_buffer);
        }
        if let Some(pm) = self.pending_map {
            pm.cap.trace(tr);
        }
    }
}

pub(crate) fn install(vm: &mut Vm, state: &mut WebGpuHostState) {
    let bp = state.proto(HostClass::GpuBuffer);
    accessor(vm, bp, "size", Some(buffer_get_size), None);
    accessor(vm, bp, "usage", Some(buffer_get_usage), None);
    accessor(vm, bp, "mapState", Some(buffer_get_map_state), None);
    accessor(vm, bp, "mappedAtCreation", Some(buffer_get_mapped_at_creation), None);
    accessor(vm, bp, "label", Some(buffer_get_label), Some(buffer_set_label));
    method(vm, bp, "mapAsync", 1, buffer_map_async);
    method(vm, bp, "getMappedRange", 0, buffer_get_mapped_range);
    method(vm, bp, "unmap", 0, buffer_unmap);
    method(vm, bp, "destroy", 0, buffer_destroy);
}

pub(crate) fn device_create_buffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let dev_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuDevice))?;
    let desc = arg(args, 0);
    if desc.is_nullish() {
        return Err(cx.vm.type_error("createBuffer requires a GPUBufferDescriptor"));
    }
    let size_v = prop(cx, desc, "size")?;
    if size_v.is_undefined() {
        return Err(cx.vm.type_error("GPUBufferDescriptor.size is required"));
    }
    let size = to_u64_enforced(cx, size_v, "size")?;
    let usage_v = prop(cx, desc, "usage")?;
    if usage_v.is_undefined() {
        return Err(cx.vm.type_error("GPUBufferDescriptor.usage is required"));
    }
    let usage_bits = cx.to_uint32(usage_v)?;
    let mapped_at_creation = opt_bool(cx, desc, "mappedAtCreation", false)?;
    let label = opt_label(cx, desc)?;

    let mut validation_err: Option<String> = None;
    if usage_bits == 0 || (usage_bits & !BUFFER_USAGE_ALL_KNOWN) != 0 {
        validation_err = Some(format!("Invalid GPUBufferUsage flags: {usage_bits:#x}"));
    } else if (usage_bits & BUFFER_USAGE_MAP_READ) != 0
        && (usage_bits & !(BUFFER_USAGE_MAP_READ | BUFFER_USAGE_COPY_DST)) != 0
    {
        validation_err = Some("GPUBufferUsage.MAP_READ can only be combined with COPY_DST".into());
    } else if (usage_bits & BUFFER_USAGE_MAP_WRITE) != 0
        && (usage_bits & !(BUFFER_USAGE_MAP_WRITE | BUFFER_USAGE_COPY_SRC)) != 0
    {
        validation_err = Some("GPUBufferUsage.MAP_WRITE can only be combined with COPY_SRC".into());
    } else if mapped_at_creation && (size % 4 != 0) {
        validation_err = Some("Buffer size must be a multiple of 4 when mappedAtCreation is true".into());
    }

    let usage = GpuBufferUsage(usage_bits);
    let aligned_size = if size == 0 { 0 } else { (size + 3) & !3 };
    let (buf_val, gpu_err) = with_state(cx, |vm, s| {
        let mut backend_id = None;
        let mut gpu_err = None;
        if validation_err.is_none() {
            if let Some(dev) = s.devices.get_mut(&dev_id) {
                if size > dev.limits.max_buffer_size {
                    gpu_err = Some(GpuError::Validation(format!(
                        "Buffer size {size} exceeds maxBufferSize {}",
                        dev.limits.max_buffer_size
                    )));
                } else {
                    match dev.backend.create_buffer(GpuBufferDesc {
                        size: aligned_size,
                        usage,
                        label: if label.is_empty() { None } else { Some(label.clone()) },
                    }) {
                        Ok(bid) => backend_id = Some(bid),
                        Err(e) => gpu_err = Some(e),
                    }
                }
            }
        }
        if mapped_at_creation && matches!(gpu_err, Some(GpuError::OutOfMemory(_) | GpuError::QuotaExceeded(_))) {
            return Err(vm.range_error("Buffer allocation failed with mappedAtCreation"));
        }
        let id = s.fresh_id();
        let obj = s.alloc_host(vm, HostClass::GpuBuffer, id, vec![this]);
        let (map_state, map_mode, mapped_range) = if mapped_at_creation {
            (BufferMapState::Mapped, MAP_MODE_WRITE, (0, size))
        } else {
            (BufferMapState::Unmapped, 0, (0, 0))
        };
        s.buffers.insert(
            id,
            BufferState {
                device_id: dev_id,
                backend_id,
                size,
                usage,
                label,
                map_state,
                map_mode,
                mapped_at_creation,
                initial_mapped_at_creation: mapped_at_creation,
                mapped_range,
                mapped_buffers: Vec::new(),
                pending_map: None,
                destroyed: false,
            },
        );
        Ok((JsValue::from_obj(obj), gpu_err))
    })?;

    if let Some(msg) = validation_err {
        record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?;
    } else if let Some(e) = gpu_err {
        record_gpu_error(cx, dev_id, e)?;
    }
    Ok(buf_val)
}

fn buffer_get_size(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuBuffer)?;
        Ok(JsValue::number(s.buffers.get(&id).map_or(0, |b| b.size) as f64))
    })
}

fn buffer_get_usage(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuBuffer)?;
        Ok(JsValue::from_i32(s.buffers.get(&id).map_or(0, |b| b.usage.0) as i32))
    })
}

fn buffer_get_map_state(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuBuffer)?;
        let st = s.buffers.get(&id).map_or(BufferMapState::Unmapped, |b| b.map_state);
        Ok(vm.new_string(st.as_str()))
    })
}

fn buffer_get_mapped_at_creation(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuBuffer)?;
        let m = s.buffers.get(&id).is_some_and(|b| b.initial_mapped_at_creation);
        Ok(JsValue::from_bool(m))
    })
}

fn buffer_get_label(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuBuffer)?;
        let l = s.buffers.get(&id).map_or("", |b| b.label.as_str()).to_string();
        Ok(vm.new_string(&l))
    })
}

fn buffer_set_label(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let text = cx.to_string(arg(args, 0))?.to_string();
    with_state(cx, |vm, s| {
        let id = s.receiver_id(vm, this, HostClass::GpuBuffer)?;
        if let Some(b) = s.buffers.get_mut(&id) { b.label = text; }
        Ok(JsValue::UNDEFINED)
    })
}

fn buffer_map_async(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let buf_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuBuffer))?;
    let mode = cx.to_uint32(arg(args, 0))?;
    let off_arg = arg(args, 1);
    let size_arg = arg(args, 2);
    let offset = if off_arg.is_undefined() { 0 } else { to_u64_enforced(cx, off_arg, "offset")? };
    let size_opt = if size_arg.is_undefined() { None } else { Some(to_u64_enforced(cx, size_arg, "size")?) };

    let (dev_id, size, err) = with_state(cx, |vm, s| {
        let b = s.buffers.get(&buf_id).ok_or_else(|| vm.type_error("Invalid GPUBuffer"))?;
        let size = size_opt.unwrap_or_else(|| b.size.saturating_sub(offset));
        let err = if b.destroyed {
            Some("Cannot map a destroyed GPUBuffer".to_string())
        } else if b.map_state != BufferMapState::Unmapped {
            Some("GPUBuffer is already mapped or pending mapAsync".to_string())
        } else if mode != MAP_MODE_READ && mode != MAP_MODE_WRITE {
            Some(format!("Invalid GPUMapMode: {mode}"))
        } else if mode == MAP_MODE_READ && !b.usage.contains(GpuBufferUsage::MAP_READ) {
            Some("GPUBuffer lacks MAP_READ usage".to_string())
        } else if mode == MAP_MODE_WRITE && !b.usage.contains(GpuBufferUsage::MAP_WRITE) {
            Some("GPUBuffer lacks MAP_WRITE usage".to_string())
        } else if offset % 8 != 0 {
            Some("mapAsync offset must be a multiple of 8".to_string())
        } else if size % 4 != 0 {
            Some("mapAsync size must be a multiple of 4".to_string())
        } else if offset.checked_add(size).is_none_or(|end| end > b.size) {
            Some("mapAsync range exceeds buffer size".to_string())
        } else {
            None
        };
        Ok((b.device_id, size, err))
    })?;

    if let Some(msg) = err {
        record_device_error(cx, dev_id, GpuErrorKind::Validation, &msg)?;
        let exc = dom_exception_val(cx.vm, "OperationError", &msg);
        return rejected_promise(cx, exc);
    }

    let cap = Capability::new(cx)?;
    cap.root(cx);
    let cb = with_state(cx, |_, s| {
        if let Some(b) = s.buffers.get_mut(&buf_id) {
            b.map_state = BufferMapState::Pending;
            b.pending_map = Some(PendingMap { cap, mode, offset, size });
        }
        s.pending_map_completions.push(buf_id);
        Ok(s.complete_map_fn)
    })?;
    if let Some(f) = cb {
        enqueue_native_microtask(cx, f)?;
    }
    Ok(JsValue::from_obj(cap.promise))
}

pub(crate) fn flush_pending_maps(cx: &mut JsContext<'_>, _: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let ids = with_state(cx, |_, s| Ok(std::mem::take(&mut s.pending_map_completions)))?;
    for buf_id in ids {
        let cap_opt = with_state(cx, |_, s| {
            let Some(b) = s.buffers.get_mut(&buf_id) else { return Ok(None); };
            if b.map_state != BufferMapState::Pending { return Ok(None); }
            let Some(pm) = b.pending_map.take() else { return Ok(None); };
            b.map_state = BufferMapState::Mapped;
            b.map_mode = pm.mode;
            b.mapped_range = (pm.offset, pm.size);
            Ok(Some(pm.cap))
        })?;
        if let Some(cap) = cap_opt {
            let _ = cap.resolve_with(cx, JsValue::UNDEFINED);
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn buffer_get_mapped_range(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let buf_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuBuffer))?;
    let off_arg = arg(args, 0);
    let size_arg = arg(args, 1);
    let offset = if off_arg.is_undefined() { 0 } else { to_u64_enforced(cx, off_arg, "offset")? };
    let size_opt = if size_arg.is_undefined() { None } else { Some(to_u64_enforced(cx, size_arg, "size")?) };

    with_state(cx, |vm, s| {
        let (dev_id, backend_id, range_size, mapped_at_creation, map_mode) = {
            let b = s.buffers.get(&buf_id).ok_or_else(|| vm.type_error("Invalid GPUBuffer"))?;
            if b.destroyed || b.map_state != BufferMapState::Mapped {
                return Err(throw_dom_exception(vm, "OperationError", "GPUBuffer is not mapped"));
            }
            let size = size_opt.unwrap_or_else(|| b.size.saturating_sub(offset));
            if offset % 8 != 0 || size % 4 != 0 {
                return Err(throw_dom_exception(
                    vm,
                    "OperationError",
                    "getMappedRange offset must be a multiple of 8 and size a multiple of 4",
                ));
            }
            let end = offset
                .checked_add(size)
                .ok_or_else(|| throw_dom_exception(vm, "OperationError", "getMappedRange overflow"))?;
            let (m_off, m_len) = b.mapped_range;
            if offset < m_off || end > m_off.saturating_add(m_len) {
                return Err(throw_dom_exception(
                    vm,
                    "OperationError",
                    "getMappedRange range is outside mapped buffer region",
                ));
            }
            for rec in &b.mapped_buffers {
                if !(end <= rec.offset || offset >= rec.offset.saturating_add(rec.size)) {
                    return Err(throw_dom_exception(
                        vm,
                        "OperationError",
                        "getMappedRange overlaps an already mapped range",
                    ));
                }
            }
            (b.device_id, b.backend_id, size, b.mapped_at_creation, b.map_mode)
        };

        let bytes = if mapped_at_creation || range_size == 0 {
            vec![0u8; range_size as usize]
        } else if let Some(bid) = backend_id {
            s.devices
                .get_mut(&dev_id)
                .and_then(|d| d.backend.read_buffer(bid, offset, range_size).ok())
                .unwrap_or_else(|| vec![0u8; range_size as usize])
        } else {
            vec![0u8; range_size as usize]
        };

        let ab = vm.new_array_buffer(bytes);
        let writable = mapped_at_creation || map_mode == MAP_MODE_WRITE;
        if let Some(b) = s.buffers.get_mut(&buf_id) {
            b.mapped_buffers.push(MappedRangeRecord { offset, size: range_size, array_buffer: ab, writable });
        }
        Ok(JsValue::from_obj(ab))
    })
}

fn buffer_unmap(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let buf_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuBuffer))?;
    let (dev_id, abort_cap, write_err) = with_state(cx, |vm, s| {
        let Some(b) = s.buffers.get_mut(&buf_id) else { return Ok((0, None, None)); };
        let (dev_id, backend_id, destroyed) = (b.device_id, b.backend_id, b.destroyed);
        if b.map_state == BufferMapState::Pending {
            b.map_state = BufferMapState::Unmapped;
            return Ok((dev_id, b.pending_map.take().map(|pm| pm.cap), None));
        }
        if b.map_state != BufferMapState::Mapped {
            return Ok((dev_id, None, None));
        }
        let records = std::mem::take(&mut b.mapped_buffers);
        b.map_state = BufferMapState::Unmapped;
        b.mapped_at_creation = false;
        b.mapped_range = (0, 0);
        b.map_mode = 0;

        let mut first_err: Option<GpuError> = None;
        for rec in records {
            if rec.writable && !destroyed {
                if let (Some(bid), Some(slice)) = (backend_id, vm.as_bytes_view(JsValue::from_obj(rec.array_buffer))) {
                    if !slice.is_empty() {
                        if let Some(dev) = s.devices.get_mut(&dev_id) {
                            if let Err(e) = dev.backend.write_buffer(bid, rec.offset, slice) {
                                if first_err.is_none() { first_err = Some(e); }
                            }
                        }
                    }
                }
            }
            vm.detach_array_buffer(rec.array_buffer);
        }
        Ok((dev_id, None, first_err))
    })?;

    if let Some(cap) = abort_cap {
        let err = dom_exception_val(cx.vm, "AbortError", "Buffer unmapped while mapAsync pending");
        let _ = cap.reject_with(cx, err);
    }
    if let Some(e) = write_err {
        record_gpu_error(cx, dev_id, e)?;
    }
    Ok(JsValue::UNDEFINED)
}

fn buffer_destroy(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let buf_id = with_state(cx, |vm, s| s.receiver_id(vm, this, HostClass::GpuBuffer))?;
    let abort_cap = with_state(cx, |vm, s| {
        let Some(b) = s.buffers.get_mut(&buf_id) else { return Ok(None); };
        let dev_id = b.device_id;
        let backend_id = b.backend_id.take();
        b.destroyed = true;
        b.map_state = BufferMapState::Unmapped;
        b.mapped_at_creation = false;
        b.mapped_range = (0, 0);
        for rec in b.mapped_buffers.drain(..) {
            vm.detach_array_buffer(rec.array_buffer);
        }
        let cap = b.pending_map.take().map(|pm| pm.cap);
        if let (Some(bid), Some(dev)) = (backend_id, s.devices.get_mut(&dev_id)) {
            dev.backend.destroy_buffer(bid);
        }
        Ok(cap)
    })?;
    if let Some(cap) = abort_cap {
        let err = dom_exception_val(cx.vm, "AbortError", "Buffer destroyed while mapAsync pending");
        let _ = cap.reject_with(cx, err);
    }
    Ok(JsValue::UNDEFINED)
}
