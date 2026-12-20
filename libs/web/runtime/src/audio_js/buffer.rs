//! `AudioBuffer`, `PeriodicWave` and `AudioListener`.

use super::*;

// ----- AudioBuffer -----

pub(crate) fn buf_id(vm: &Vm, h: &WebHost, v: JsValue) -> Option<u64> {
    dyn_id(vm, v, h.sub.audio.classes?.buffer).filter(|id| h.sub.audio.bufs.contains_key(id))
}
pub(crate) fn is_buffer(vm: &Vm, h: &WebHost, v: JsValue) -> bool { buf_id(vm, h, v).is_some() }

fn this_buf(cx: &mut JsContext, t: JsValue) -> JsResult<u64> {
    with_host(cx, |vm, h| buf_id(vm, h, t).ok_or_else(|| vm.type_error("Illegal invocation")))
}

/// Charge native PCM once, whether it came from JS, a decoder, a render or a processor.
/// JS channel views have their own ArrayBuffer charge in the VM.
fn charge(vm: &mut Vm, h: &mut WebHost, bytes: usize) -> JsResult<()> {
    let max = buffer_limit(&h.config);
    if bytes > h.sub.audio.available_bytes(max, bytes) {
        return Err(audio_err(vm, h, AudioError::QuotaExceeded(format!("AudioBuffers exceed {max} bytes"))));
    }
    h.sub.audio.buffer_bytes += bytes;
    // Large native buffers have tiny wrappers. Pace GC from their backing storage too.
    vm.heap.note_alloc(bytes);
    Ok(())
}

pub(crate) fn new_buffer(vm: &mut Vm, h: &mut WebHost, data: AudioBufferData) -> JsResult<JsValue> {
    charge(vm, h, data.byte_size())?;
    Ok(wrap_buffer(vm, h, data))
}

/// Transfer a PCM reservation to its JS wrapper without copying channel data.
pub(crate) fn wrap_buffer(vm: &mut Vm, h: &mut WebHost, data: AudioBufferData) -> JsValue {
    let id = h.fresh_id();
    let views = vec![None; data.number_of_channels()];
    let buf = BufRec { sample_rate: data.sample_rate(), data: Arc::new(data), views };
    audio(h).bufs.insert(id, buf);
    let class_id = classes(h).buffer;
    JsValue::from_obj(vm.alloc_host_object(Some(h.proto(vm, "AudioBuffer")), class_id, id, vec![]))
}

pub(super) fn make_buffer(cx: &mut JsContext, ch: f64, len: f64, sr: f64) -> JsResult<JsValue> {
    let (ch, len) = (ch as usize, len as usize);
    let bytes = ch.saturating_mul(len).saturating_mul(4);
    let pressure = with_host(cx, |_, h| {
        let max = buffer_limit(&h.config);
        Ok(h.config.audio_limits.max_decoded_buffer_bytes == makepad_web_audio::AudioLimits::default().max_decoded_buffer_bytes
            && bytes <= max && bytes > h.sub.audio.available_bytes(max, bytes))
    })?;
    if pressure { cx.collect_garbage(); }
    let (vm, h) = host_parts(cx)?;
    let remaining = h.sub.audio.available_bytes(buffer_limit(&h.config), bytes);
    let data = AudioBufferData::new(ch, len, sr as f32, remaining).map_err(|e| audio_err(vm, h, e))?;
    new_buffer(vm, h, data)
}

/// The engine may still be playing this version. Charge the fork before copying, and let
/// the control thread release the old charge when it reclaims the last playing source.
fn make_writable(vm: &mut Vm, h: &mut WebHost, id: u64) -> JsResult<()> {
    let data = &h.sub.audio.bufs[&id].data;
    if Arc::strong_count(data) == 1 { return Ok(()); }
    let bytes = data.byte_size();
    let old = Arc::downgrade(data);
    charge(vm, h, bytes)?;
    let a = audio(h);
    a.snapshots.push((old, bytes));
    Arc::make_mut(&mut a.bufs.get_mut(&id).unwrap().data);
    Ok(())
}

fn samples(bytes: &[u8]) -> impl Iterator<Item = f32> + '_ {
    bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// Acquire immutable content. Exposed arrays stay readable but no longer write through.
/// With no exposed views, repeated playback shares the same PCM with no sample copies.
pub(crate) fn snapshot(vm: &mut Vm, h: &mut WebHost, v: JsValue) -> Option<Arc<AudioBufferData>> {
    let id = buf_id(vm, h, v)?;
    let b = audio(h).bufs.get_mut(&id)?;
    if b.views.iter().any(Option::is_some) {
        let transferred = b.views.iter().flatten().any(|&o| vm.as_bytes_view(JsValue::from_obj(o)).is_none());
        // getChannelData made this version exclusive before exposing the first view.
        let data = Arc::get_mut(&mut b.data).expect("writable AudioBuffer");
        for (ch, view) in b.views.iter_mut().enumerate() {
            let dst = data.channel_data_mut(ch).ok()?;
            let src = view.take().and_then(|o| vm.as_bytes_view(JsValue::from_obj(o)));
            if transferred { dst.fill(0.0); }
            else if let Some(bytes) = src {
                for (out, sample) in dst.iter_mut().zip(samples(bytes)) { *out = sample; }
            }
        }
    }
    Some(b.data.clone())
}

fn chan_index(cx: &mut JsContext, id: u64, v: JsValue) -> JsResult<usize> {
    let ch = cx.to_uint32(v)? as usize;
    let (vm, h) = host_parts(cx)?;
    let n = h.sub.audio.bufs[&id].views.len();
    if ch >= n { return Err(h.dom_exception(vm, "IndexSizeError", "channel index out of range")); }
    Ok(ch)
}

pub(super) fn install_buffer(vm: &mut Vm, h: &mut WebHost) {
    let p = define_interface(vm, h, "AudioBuffer", "", |cx, _, a| {
        new_proto(cx, "AudioBuffer")?;
        let o = arg(a, 0);
        if !o.is_object() { return Err(cx.vm.type_error("AudioBuffer needs an options object")); }
        let ch = opt_num(cx, o, "numberOfChannels")?.unwrap_or(1.0);
        let (Some(len), Some(sr)) = (opt_num(cx, o, "length")?, opt_num(cx, o, "sampleRate")?) else {
            return Err(cx.vm.type_error("AudioBuffer needs a length and a sampleRate"));
        };
        make_buffer(cx, ch, len, sr)
    });
    accessor(vm, p, "sampleRate", Some(|cx, t, _| { let id = this_buf(cx, t)?; with_host(cx, |_, h| Ok(JsValue::number(f64::from(h.sub.audio.bufs[&id].sample_rate)))) }), None);
    accessor(vm, p, "length", Some(|cx, t, _| { let id = this_buf(cx, t)?; with_host(cx, |_, h| Ok(JsValue::number(h.sub.audio.bufs[&id].data.length() as f64))) }), None);
    accessor(vm, p, "duration", Some(|cx, t, _| {
        let id = this_buf(cx, t)?;
        with_host(cx, |_, h| { let b = &h.sub.audio.bufs[&id]; Ok(JsValue::number(b.data.duration())) })
    }), None);
    accessor(vm, p, "numberOfChannels", Some(|cx, t, _| { let id = this_buf(cx, t)?; with_host(cx, |_, h| Ok(JsValue::number(h.sub.audio.bufs[&id].views.len() as f64))) }), None);
    method(vm, p, "getChannelData", 1, |cx, t, a| {
        let id = this_buf(cx, t)?;
        if a.is_empty() { return Err(cx.vm.type_error("getChannelData() needs a channel index")); }
        let ch = chan_index(cx, id, arg(a, 0))?;
        let (vm, h) = host_parts(cx)?;
        let b = &h.sub.audio.bufs[&id];
        if let Some(arr) = b.views[ch] { return Ok(JsValue::from_obj(arr)); }
        let len = b.data.length();
        vm.check_block_len(len * 4)?;
        vm.check_alloc(len * 4)?;
        make_writable(vm, h, id)?;
        let b = audio(h).bufs.get_mut(&id).unwrap();
        let samples = b.data.channel_data(ch).unwrap();
        let bytes = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        let buffer = vm.new_array_buffer(bytes);
        let arr = vm.alloc_typed_array(TypedArrayKind::Float32, buffer, 0, len);
        b.views[ch] = Some(arr);
        Ok(JsValue::from_obj(arr))
    });
    method(vm, p, "copyFromChannel", 2, |cx, t, a| {
        let id = this_buf(cx, t)?;
        let dst = arg(a, 0);
        with_host(cx, |vm, _| {
            let Some((buf, _, _)) = f32_view(vm, dst) else { return Err(vm.type_error("destination must be a Float32Array")); };
            if vm.array_buffer_bytes(buf).is_none() { return Err(vm.type_error("destination must be an unshared, attached Float32Array")); }
            Ok(())
        })?;
        let ch = chan_index(cx, id, arg(a, 1))?;
        let start = if arg(a, 2).is_undefined() { 0 } else { cx.to_uint32(a[2])? as usize };
        let (vm, h) = host_parts(cx)?;
        let b = &h.sub.audio.bufs[&id];
        let n = f32_view(vm, dst).map_or(0, |(_, _, len)| len.min(b.data.length().saturating_sub(start)));
        if n == 0 { return Ok(JsValue::UNDEFINED); }
        if let Some(o) = b.views[ch] {
            // Source and destination can alias.
            let src = vm.as_bytes_view(JsValue::from_obj(o)).map_or_else(|| vec![0.0; n],
                |bytes| samples(&bytes[start * 4..][..n * 4]).collect());
            write_typed(vm, dst, &src, &[]);
        } else {
            write_typed(vm, dst, &b.data.channel_data(ch).unwrap()[start..][..n], &[]);
        }
        Ok(JsValue::UNDEFINED)
    });
    method(vm, p, "copyToChannel", 2, |cx, t, a| {
        let id = this_buf(cx, t)?;
        let src_v = arg(a, 0);
        with_host(cx, |vm, _| {
            let Some((buf, _, _)) = f32_view(vm, src_v) else { return Err(vm.type_error("source must be a Float32Array")); };
            if vm.array_buffer_bytes(buf).is_none() { return Err(vm.type_error("source must be an unshared, attached Float32Array")); }
            Ok(())
        })?;
        let ch = chan_index(cx, id, arg(a, 1))?;
        let start = if arg(a, 2).is_undefined() { 0 } else { cx.to_uint32(a[2])? as usize };
        let (vm, h) = host_parts(cx)?;
        let b = &h.sub.audio.bufs[&id];
        let n = b.data.length().saturating_sub(start);
        let bytes = vm.as_bytes_view(src_v).unwrap_or_default();
        if n == 0 || bytes.is_empty() { return Ok(JsValue::UNDEFINED); }
        if let Some(o) = b.views[ch] {
            let src: Vec<_> = samples(bytes).take(n).collect();
            write_typed_at(vm, JsValue::from_obj(o), start, &src, &[]);
        } else {
            make_writable(vm, h, id)?;
            let b = audio(h).bufs.get_mut(&id).unwrap();
            let dst = Arc::get_mut(&mut b.data).unwrap().channel_data_mut(ch).unwrap();
            let bytes = vm.as_bytes_view(src_v).unwrap_or_default();
            for (out, sample) in dst[start..].iter_mut().zip(samples(bytes)) { *out = sample; }
        }
        Ok(JsValue::UNDEFINED)
    });
}

// ----- PeriodicWave and AudioListener -----

pub(super) fn make_wave(cx: &mut JsContext, real: Option<Vec<f32>>, imag: Option<Vec<f32>>, disable: bool) -> JsResult<JsValue> {
    let (real, imag) = match (real, imag) {
        (Some(r), Some(i)) => (r, i),
        (Some(r), None) => { let n = r.len(); (r, vec![0.0; n]) }
        (None, Some(i)) => (vec![0.0; i.len()], i),
        (None, None) => (vec![0.0, 0.0], vec![0.0, 1.0]),
    };
    let (vm, h) = host_parts(cx)?;
    let wave = PeriodicWaveData::from_fourier(&real, &imag, disable, h.config.audio_limits.max_periodic_wave_len).map_err(|e| audio_err(vm, h, e))?;
    let id = h.fresh_id();
    audio(h).waves.insert(id, Arc::new(wave));
    let class_id = classes(h).wave;
    Ok(JsValue::from_obj(vm.alloc_host_object(Some(h.proto(vm, "PeriodicWave")), class_id, id, vec![])))
}

/// A restricted `sequence<float>` of PeriodicWave coefficients (non-finite is a `TypeError`).
pub(super) fn wave_seq(cx: &mut JsContext, v: JsValue) -> JsResult<Vec<f32>> {
    Ok(idl_seq(cx, v, true, "a PeriodicWave coefficient")?.into_iter().map(|x| x as f32).collect())
}

fn set_params(cx: &mut JsContext, t: JsValue, a: &[JsValue], names: &[&str]) -> JsResult<JsValue> {
    let mut vals = Vec::with_capacity(names.len());
    for (i, name) in names.iter().enumerate() { vals.push(idl_num(cx, arg(a, i), true, name)?); }
    let (vm, h) = host_parts(cx)?;
    if h.sub.audio.classes.and_then(|c| dyn_id(vm, t, c.listener)).is_none() { return Err(vm.type_error("Illegal invocation")); }
    for (n, v) in names.iter().zip(vals) {
        let p = crate::audio_host::slot(vm, h, t, n)?;
        set_param_value(vm, h, p, v)?;
    }
    Ok(JsValue::UNDEFINED)
}

pub(super) fn install_wave_listener(vm: &mut Vm, h: &mut WebHost) {
    define_interface(vm, h, "PeriodicWave", "", |cx, _, a| {
        new_proto(cx, "PeriodicWave")?;
        if with_host(cx, |vm, h| Ok(ctx_id(vm, h, arg(a, 0))))?.is_none() { return Err(cx.vm.type_error("the first argument must be a BaseAudioContext")); }
        let o = arg(a, 1);
        let (mut real, mut imag, mut disable) = (None, None, false);
        if o.is_object() {
            let r = cx.get_named(o, "real")?;
            if !r.is_undefined() { real = Some(wave_seq(cx, r)?); }
            let i = cx.get_named(o, "imag")?;
            if !i.is_undefined() { imag = Some(wave_seq(cx, i)?); }
            let d = cx.get_named(o, "disableNormalization")?;
            disable = cx.vm.truthy(d);
        }
        make_wave(cx, real, imag, disable)
    });
    let l = define_interface(vm, h, "AudioListener", "", illegal);
    method(vm, l, "setPosition", 3, |cx, t, a| set_params(cx, t, a, &["positionX", "positionY", "positionZ"]));
    method(vm, l, "setOrientation", 6, |cx, t, a| set_params(cx, t, a, &["forwardX", "forwardY", "forwardZ", "upX", "upY", "upZ"]));
}
