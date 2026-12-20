#![forbid(unsafe_code)]

//! `GPUBuffer` mappings. Only the owner can detach a mapped range. Unmapping
//! takes back its allocation for writeback without copying the bytes.

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{GcTracer, JsContext, JsException, JsValue, ObjId};
use makepad_web_types::{GpuBufferDesc, GpuBufferId, GpuBufferUsage, GpuError};

use crate::adapter_device::{record_device_error, record_gpu_error};
use crate::constants::{
    BUFFER_USAGE_ALL_KNOWN, BUFFER_USAGE_COPY_DST, BUFFER_USAGE_COPY_SRC, BUFFER_USAGE_MAP_READ,
    BUFFER_USAGE_MAP_WRITE, MAP_MODE_READ, MAP_MODE_WRITE,
};
use crate::helpers::{
    getters, label_accessor, arg, dom_exception_val, enqueue_native_microtask, method, opt_bool, opt_label, prop,
    rejected_promise, throw_dom_exception, to_u32_enforced, to_u64_enforced, with_state, Capability,
};
use crate::{creation_result, GpuErrorKind, HostClass, WebGpuHostState};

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
    pub fence: u64,
    pub mode: u32,
    pub offset: u64,
    pub size: u64,
    /// A mapping the device timeline refuses: its promise rejects with this DOMException name
    /// and message when the mapping would have completed.
    pub fail: Option<(&'static str, &'static str)>,
}

pub(crate) struct BufferState {
    /// The `GPUBuffer` object: kept alive while a mapping is pending.
    pub obj: ObjId,
    pub device_id: u64,
    /// Kept once destroyed: a submit naming it fails.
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
    /// Whether creation succeeded (an invalid buffer stays an object that every use rejects).
    pub valid: bool,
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
    getters!(vm, bp, GpuBuffer, optional buffers, |vm, b| {
        "size" => JsValue::number(b.map_or(0, |b| b.size) as f64),
        "usage" => JsValue::from_i32(b.map_or(0, |b| b.usage.0) as i32),
        "mapState" => vm.new_string(b.map_or(BufferMapState::Unmapped, |b| b.map_state).as_str()),
        "mappedAtCreation" => JsValue::from_bool(b.is_some_and(|b| b.initial_mapped_at_creation)),
    });
    label_accessor!(vm, state, GpuBuffer, buffers.label);
    method(vm, bp, "mapAsync", 1, buffer_map_async);
    method(vm, bp, "getMappedRange", 0, buffer_get_mapped_range);
    method(vm, bp, "unmap", 0, buffer_unmap);
    method(vm, bp, "destroy", 0, buffer_destroy);
}

pub(crate) fn device_create_buffer(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let (dev_id, desc) = HostClass::GpuDevice
        .required_descriptor(cx, this, args, "createBuffer requires a GPUBufferDescriptor")?;
    let size_v = prop(cx, desc, "size")?;
    if size_v.is_undefined() {
        return Err(cx.vm.type_error("GPUBufferDescriptor.size is required"));
    }
    let size = to_u64_enforced(cx, size_v, "size")?;
    let usage_v = prop(cx, desc, "usage")?;
    if usage_v.is_undefined() {
        return Err(cx.vm.type_error("GPUBufferDescriptor.usage is required"));
    }
    let usage_bits = to_u32_enforced(cx, usage_v, "usage")?;
    let mapped_at_creation = opt_bool(cx, desc, "mappedAtCreation", false)?;
    let label = opt_label(cx, desc)?;
    // WebGPU createBuffer: a mapping that cannot exist throws before any validation
    // (misaligned size, or a data block `CreateByteDataBlock` cannot allocate: past the
    // engine's array buffer length or the script heap). A buffer invalid for other reasons (over
    // maxBufferSize) still maps; its ranges are allocated, fallibly, by getMappedRange.
    if mapped_at_creation {
        if size % 4 != 0 {
            return Err(cx.vm.range_error("Buffer size must be a multiple of 4 when mappedAtCreation is true"));
        }
        let bytes = usize::try_from(size).map_err(|_| cx.vm.range_error("Buffer size does not fit in memory"))?;
        cx.vm.check_block_len(bytes)?;
        if bytes > cx.vm.budget.max_heap_bytes {
            return Err(cx.vm.range_error("Buffer size exceeds the script heap"));
        }
    }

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
        let (id, obj) = s.fresh_host(vm, HostClass::GpuBuffer, vec![this]);
        let (map_state, map_mode, mapped_range) = if mapped_at_creation {
            (BufferMapState::Mapped, MAP_MODE_WRITE, (0, size))
        } else {
            (BufferMapState::Unmapped, 0, (0, 0))
        };
        s.buffers.insert(
            id,
            BufferState {
                obj,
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
                valid: validation_err.is_none() && gpu_err.is_none(),
            },
        );
        Ok((JsValue::from_obj(obj), gpu_err))
    })?;

    creation_result(cx, dev_id, buf_val, validation_err.map(GpuError::Validation).or(gpu_err))
}

/// `mapAsync`: a promise operation, so an argument that fails conversion rejects it.
fn buffer_map_async(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    match map_async_args(cx, this, args) {
        Ok((buf_id, mode, offset, size_opt)) => map_async(cx, buf_id, mode, offset, size_opt),
        Err(JsException::Thrown(e)) => rejected_promise(cx, e),
        Err(e) => Err(e),
    }
}

fn map_async_args(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<(u64, u32, u64, Option<u64>)> {
    let buf_id = HostClass::GpuBuffer.receiver(cx, this)?;
    let mode = to_u32_enforced(cx, arg(args, 0), "mode")?;
    let off_arg = arg(args, 1);
    let size_arg = arg(args, 2);
    let offset = if off_arg.is_undefined() { 0 } else { to_u64_enforced(cx, off_arg, "offset")? };
    let size_opt = if size_arg.is_undefined() { None } else { Some(to_u64_enforced(cx, size_arg, "size")?) };
    Ok((buf_id, mode, offset, size_opt))
}

fn map_async(cx: &mut JsContext<'_>, buf_id: u64, mode: u32, offset: u64, size_opt: Option<u64>) -> JsResult<JsValue> {
    // WebGPU mapAsync: a buffer already mapped or mapping rejects at once; every other refusal
    // (with a validation error, or an AbortError on a lost device) rejects when the mapping
    // would have completed, the buffer "pending" until then.
    let (dev_id, size, early, fail) = with_state(cx, |vm, s| {
        let b = s.buffers.get(&buf_id).ok_or_else(|| vm.type_error("Invalid GPUBuffer"))?;
        let size = size_opt.unwrap_or_else(|| b.size.saturating_sub(offset));
        let dev_live = s.devices.get(&b.device_id).is_some_and(|d| !d.destroyed && !d.lost_settled);
        let early = match b.map_state {
            BufferMapState::Mapped => Some("GPUBuffer is already mapped"),
            BufferMapState::Pending => Some("GPUBuffer has a mapAsync pending"),
            BufferMapState::Unmapped => None,
        };
        let invalid = if !b.valid {
            Some("Cannot map an invalid GPUBuffer")
        } else if b.destroyed {
            Some("Cannot map a destroyed GPUBuffer")
        } else if mode != MAP_MODE_READ && mode != MAP_MODE_WRITE {
            Some("mapAsync mode must be exactly one of READ and WRITE")
        } else if mode == MAP_MODE_READ && !b.usage.contains(GpuBufferUsage::MAP_READ) {
            Some("GPUBuffer lacks MAP_READ usage")
        } else if mode == MAP_MODE_WRITE && !b.usage.contains(GpuBufferUsage::MAP_WRITE) {
            Some("GPUBuffer lacks MAP_WRITE usage")
        } else if offset % 8 != 0 {
            Some("mapAsync offset must be a multiple of 8")
        } else if size % 4 != 0 {
            Some("mapAsync size must be a multiple of 4")
        } else if offset.checked_add(size).is_none_or(|end| end > b.size) {
            Some("mapAsync range exceeds buffer size")
        } else {
            None
        };
        let fail = match (early, dev_live) {
            (Some(_), _) => None,
            (None, false) => Some(("AbortError", "The GPUDevice is lost")),
            (None, true) => invalid.map(|m| ("OperationError", m)),
        };
        Ok((b.device_id, size, early, fail))
    })?;

    if let Some(msg) = early {
        record_device_error(cx, dev_id, GpuErrorKind::Validation, msg)?;
        let exc = dom_exception_val(cx.vm, "OperationError", msg);
        return rejected_promise(cx, exc);
    }
    if let Some(("OperationError", msg)) = fail {
        record_device_error(cx, dev_id, GpuErrorKind::Validation, msg)?;
    }

    let cap = Capability::new(cx)?;
    cap.root(cx);
    let cb = with_state(cx, |_, s| {
        if let Some(b) = s.buffers.get_mut(&buf_id) {
            b.map_state = BufferMapState::Pending;
            let fence = s.devices.get(&dev_id).map_or(0, |d| d.last_submitted_fence);
            b.pending_map = Some(PendingMap { cap, mode, offset, size, fail, fence });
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
            let Some(pm) = b.pending_map else { return Ok(None) };
            if pm.fail.is_none() && s.devices.get(&b.device_id).is_some_and(|d| d.last_completed_fence < pm.fence) {
                // A later poll_devices completes the map. A microtask that
                // rescheduled itself here would starve the device poll.
                s.pending_map_completions.push(buf_id);
                return Ok(None);
            }
            b.pending_map = None;
            if pm.fail.is_some() {
                b.map_state = BufferMapState::Unmapped;
            } else {
                b.map_state = BufferMapState::Mapped;
                b.map_mode = pm.mode;
                b.mapped_range = (pm.offset, pm.size);
            }
            Ok(Some((pm.cap, pm.fail)))
        })?;
        match cap_opt {
            Some((cap, None)) => { let _ = cap.resolve_with(cx, JsValue::UNDEFINED); }
            Some((cap, Some((name, msg)))) => {
                let exc = dom_exception_val(cx.vm, name, msg);
                let _ = cap.reject_with(cx, exc);
            }
            None => {}
        }
    }
    Ok(JsValue::UNDEFINED)
}

fn buffer_get_mapped_range(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let buf_id = HostClass::GpuBuffer.receiver(cx, this)?;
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

        // The range's bytes: zeros for a new mapping (allocated fallibly: an invalid buffer may be
        // far past memory), the buffer's contents for a read or write mapping.
        let len = usize::try_from(range_size).ok().filter(|&n| n <= vm.budget.max_heap_bytes);
        let zeros = |vm: &mut Vm| {
            let mut v = Vec::new();
            match len.filter(|&n| v.try_reserve_exact(n).is_ok()) {
                Some(n) => { v.resize(n, 0u8); Ok(v) }
                None => Err(vm.range_error("getMappedRange could not allocate its range")),
            }
        };
        let bytes = match backend_id {
            Some(bid) if !mapped_at_creation && range_size != 0 => {
                let read = s.devices.get_mut(&dev_id).map(|d| d.backend.read_buffer(bid, offset, range_size));
                match read {
                    Some(Ok(bytes)) => bytes,
                    _ => return Err(throw_dom_exception(vm, "OperationError", "The GPUBuffer's mapped contents could not be read")),
                }
            }
            _ => zeros(vm)?,
        };

        let ab = vm.new_array_buffer_with_detach_key(bytes, buf_id);
        let writable = mapped_at_creation || map_mode == MAP_MODE_WRITE;
        if let Some(b) = s.buffers.get_mut(&buf_id) {
            b.mapped_buffers.push(MappedRangeRecord { offset, size: range_size, array_buffer: ab, writable });
        }
        Ok(JsValue::from_obj(ab))
    })
}

fn buffer_unmap(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let buf_id = HostClass::GpuBuffer.receiver(cx, this)?;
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
            let bytes = vm.detach_array_buffer_with_key(rec.array_buffer, buf_id);
            if rec.writable && !destroyed {
                if let (Some(bid), Some(data), Some(dev)) = (backend_id, bytes, s.devices.get_mut(&dev_id)) {
                    if !data.is_empty() {
                        if let Err(e) = dev.backend.write_buffer(bid, rec.offset, &data) {
                            first_err.get_or_insert(e);
                        }
                    }
                }
            }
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
    let buf_id = HostClass::GpuBuffer.receiver(cx, this)?;
    let abort_cap = with_state(cx, |vm, s| {
        let Some(b) = s.buffers.get_mut(&buf_id) else { return Ok(None); };
        let dev_id = b.device_id;
        let backend_id = b.backend_id.filter(|_| !b.destroyed);
        b.destroyed = true;
        b.map_state = BufferMapState::Unmapped;
        b.mapped_at_creation = false;
        b.mapped_range = (0, 0);
        for rec in b.mapped_buffers.drain(..) {
            vm.detach_array_buffer_with_key(rec.array_buffer, buf_id);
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
