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

/// The wrapper of a new `AudioBuffer` holding `data` (counted against the buffer quota).
pub(crate) fn new_buffer(vm: &mut Vm, h: &mut WebHost, data: AudioBufferData) -> JsValue {
    let id = h.fresh_id();
    let chans = (0..data.number_of_channels()).map(|c| Chan::Rust(data.channel_data(c).map(<[f32]>::to_vec).unwrap_or_default())).collect();
    let bytes = data.byte_size();
    let a = audio(h);
    a.buffer_bytes += bytes;
    a.bufs.insert(id, BufRec { sample_rate: data.sample_rate(), length: data.length(), chans, bytes });
    let class_id = classes(h).buffer;
    JsValue::from_obj(vm.alloc_host_object(Some(h.protos["AudioBuffer"]), class_id, id, vec![]))
}

pub(super) fn make_buffer(cx: &mut JsContext, ch: f64, len: f64, sr: f64) -> JsResult<JsValue> {
    with_host(cx, |vm, h| {
        let max = h.config.audio_limits.max_decoded_buffer_bytes;
        let data = AudioBufferData::new(ch as usize, len as usize, sr as f32, max).map_err(|e| audio_err(vm, h, e))?;
        if h.sub.audio.buffer_bytes + data.byte_size() > max {
            return Err(audio_err(vm, h, AudioError::QuotaExceeded(format!("AudioBuffers exceed {max} bytes"))));
        }
        Ok(new_buffer(vm, h, data))
    })
}

/// A channel's samples, wherever they live (a detached `Float32Array` reads as silence).
fn read_chan(vm: &Vm, c: &Chan, len: usize) -> Vec<f32> {
    match c {
        Chan::Rust(v) => v.clone(),
        Chan::Js(o) => {
            let bytes = vm.as_bytes_view(JsValue::from_obj(*o)).unwrap_or(&[]);
            let mut v: Vec<f32> = bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
            v.resize(len, 0.0);
            v
        }
    }
}

/// W3C "acquire the content" of the `AudioBuffer` `v` for the engine: an immutable copy of its
/// samples. Arrays `getChannelData()` handed out stop being the buffer's storage: later writes
/// to them no longer reach it, and the next call returns a fresh array of the acquired content.
/// They stay readable (script keeps reading its reference copy of what it wrote, as browsers
/// let it). When script already detached one of them (transferred it), every channel acquires
/// as silence.
pub(crate) fn snapshot(vm: &mut Vm, h: &mut WebHost, v: JsValue) -> Option<Arc<AudioBufferData>> {
    let id = buf_id(vm, h, v)?;
    let b = audio(h).bufs.get_mut(&id)?;
    let len = b.length;
    let transferred = b.chans.iter().any(|c| matches!(c, Chan::Js(o) if vm.as_bytes_view(JsValue::from_obj(*o)).is_none()));
    let mut chans = Vec::with_capacity(b.chans.len());
    for c in b.chans.iter_mut() {
        let samples = if transferred { vec![0.0; len] } else { read_chan(vm, c, len) };
        if let Chan::Js(_) = *c { *c = Chan::Rust(samples.clone()); }
        chans.push(samples);
    }
    AudioBufferData::from_planar(b.sample_rate, chans).ok().map(Arc::new)
}

fn chan_index(cx: &mut JsContext, id: u64, v: JsValue) -> JsResult<usize> {
    let ch = cx.to_uint32(v)? as usize;
    with_host(cx, |vm, h| {
        let n = h.sub.audio.bufs[&id].chans.len();
        if ch >= n { return Err(h.dom_exception(vm, "IndexSizeError", "channel index out of range")); }
        Ok(ch)
    })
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
    accessor(vm, p, "length", Some(|cx, t, _| { let id = this_buf(cx, t)?; with_host(cx, |_, h| Ok(JsValue::number(h.sub.audio.bufs[&id].length as f64))) }), None);
    accessor(vm, p, "duration", Some(|cx, t, _| {
        let id = this_buf(cx, t)?;
        with_host(cx, |_, h| { let b = &h.sub.audio.bufs[&id]; Ok(JsValue::number(b.length as f64 / f64::from(b.sample_rate))) })
    }), None);
    accessor(vm, p, "numberOfChannels", Some(|cx, t, _| { let id = this_buf(cx, t)?; with_host(cx, |_, h| Ok(JsValue::number(h.sub.audio.bufs[&id].chans.len() as f64))) }), None);
    method(vm, p, "getChannelData", 1, |cx, t, a| {
        let id = this_buf(cx, t)?;
        let ch = chan_index(cx, id, arg(a, 0))?;
        with_host(cx, |vm, h| {
            let b = audio(h).bufs.get_mut(&id).unwrap();
            let len = b.length;
            let Chan::Rust(samples) = &mut b.chans[ch] else { let Chan::Js(o) = b.chans[ch] else { unreachable!() }; return Ok(JsValue::from_obj(o)) };
            let bytes: Vec<u8> = std::mem::take(samples).iter().flat_map(|s| s.to_le_bytes()).collect();
            let buffer = vm.new_array_buffer(bytes);
            let kind = TypedArrayKind::Float32;
            let arr = vm.alloc_typed_array(kind, buffer, 0, len);
            audio(h).bufs.get_mut(&id).unwrap().chans[ch] = Chan::Js(arr);
            Ok(JsValue::from_obj(arr))
        })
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
        with_host(cx, |vm, h| {
            let b = &h.sub.audio.bufs[&id];
            let src = read_chan(vm, &b.chans[ch], b.length);
            write_typed(vm, dst, src.get(start..).unwrap_or(&[]), &[]);
            Ok(JsValue::UNDEFINED)
        })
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
        let src = f32s(cx, src_v)?;
        with_host(cx, |vm, h| {
            let b = audio(h).bufs.get_mut(&id).unwrap();
            let len = b.length;
            let n = src.len().min(len.saturating_sub(start));
            if start >= len || n == 0 { return Ok(JsValue::UNDEFINED); }
            match &mut b.chans[ch] {
                Chan::Rust(v) => v[start..start + n].copy_from_slice(&src[..n]),
                Chan::Js(o) => {
                    let o = *o;
                    write_typed_at(vm, JsValue::from_obj(o), start, &src[..n], &[]);
                }
            }
            Ok(JsValue::UNDEFINED)
        })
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
    with_host(cx, |vm, h| {
        let wave = PeriodicWaveData::from_fourier(&real, &imag, disable, h.config.audio_limits.max_periodic_wave_len).map_err(|e| audio_err(vm, h, e))?;
        let id = h.fresh_id();
        audio(h).waves.insert(id, Arc::new(wave));
        let class_id = classes(h).wave;
        Ok(JsValue::from_obj(vm.alloc_host_object(Some(h.protos["PeriodicWave"]), class_id, id, vec![])))
    })
}

/// A restricted `sequence<float>` of PeriodicWave coefficients (non-finite is a `TypeError`).
pub(super) fn wave_seq(cx: &mut JsContext, v: JsValue) -> JsResult<Vec<f32>> {
    Ok(idl_seq(cx, v, true, "a PeriodicWave coefficient")?.into_iter().map(|x| x as f32).collect())
}

fn set_params(cx: &mut JsContext, t: JsValue, a: &[JsValue], names: &[&str]) -> JsResult<JsValue> {
    let mut vals = Vec::with_capacity(names.len());
    for (i, name) in names.iter().enumerate() { vals.push(idl_num(cx, arg(a, i), true, name)?); }
    with_host(cx, |vm, h| {
        if h.sub.audio.classes.and_then(|c| dyn_id(vm, t, c.listener)).is_none() { return Err(vm.type_error("Illegal invocation")); }
        for (n, v) in names.iter().zip(vals) {
            let p = own(vm, t.as_obj().unwrap(), n);
            set_param_value(vm, h, p, v)?;
        }
        Ok(JsValue::UNDEFINED)
    })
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
