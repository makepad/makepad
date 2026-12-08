//! `AudioNode`, `AudioScheduledSourceNode` and the concrete node interfaces: constructors
//! (`new GainNode(ctx, opts)`), the context factories (`ctx.createGain()`), `connect` /
//! `disconnect`, channel configuration and each node's own attributes and methods.

use crate::audio_host::{
    audio, audio_err, attach_media_element, extra, new_target, node_id, set_extra, Mirror, NodeRec, Owner,
};
use crate::audio_param_js::{descs, f32_view, f32s, new_param, set_param_value, write_typed, ParamTarget};
use crate::events_js::idl;
use crate::js_host::{accessor, arg, field, method, own, with_host, HostClass, WebHost};
use crate::messaging_js::{define_interface, illegal};
use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjId, ObjectKind};
use makepad_web_audio::{
    AnalyserState, AudioError, AudioSampleRing, BiquadFilterState, BiquadFilterType, ChannelCountMode,
    ChannelInterpretation, ConvolverIr, DistanceModel, EdgeTarget, GraphCommand, GraphEdge, IirFilterState, NodeId,
    NodeSpec, OscillatorType, OverSampleType, PannerConfig, PanningModel, ParamIndex,
};
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    Destination, Gain, Oscillator, BufferSource, Constant, Biquad, Iir, Delay, StereoPanner, Panner, Compressor,
    WaveShaper, Convolver, Splitter, Merger, Analyser, ElementSource, StreamSource, StreamDestination,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Destination => "AudioDestinationNode", Kind::Gain => "GainNode", Kind::Oscillator => "OscillatorNode",
            Kind::BufferSource => "AudioBufferSourceNode", Kind::Constant => "ConstantSourceNode",
            Kind::Biquad => "BiquadFilterNode", Kind::Iir => "IIRFilterNode", Kind::Delay => "DelayNode",
            Kind::StereoPanner => "StereoPannerNode", Kind::Panner => "PannerNode", Kind::Compressor => "DynamicsCompressorNode",
            Kind::WaveShaper => "WaveShaperNode", Kind::Convolver => "ConvolverNode", Kind::Splitter => "ChannelSplitterNode",
            Kind::Merger => "ChannelMergerNode", Kind::Analyser => "AnalyserNode", Kind::ElementSource => "MediaElementAudioSourceNode",
            Kind::StreamSource => "MediaStreamAudioSourceNode", Kind::StreamDestination => "MediaStreamAudioDestinationNode",
        }
    }
    /// The attributes a constructor's options object may set, in the order they apply.
    fn options(self) -> &'static [&'static str] {
        match self {
            Kind::Oscillator => &["type", "periodicWave"],
            Kind::BufferSource => &["buffer", "loop", "loopStart", "loopEnd"],
            Kind::Biquad => &["type"],
            Kind::Panner => &["panningModel", "distanceModel", "refDistance", "maxDistance", "rolloffFactor", "coneInnerAngle", "coneOuterAngle", "coneOuterGain"],
            Kind::WaveShaper => &["curve", "oversample"],
            Kind::Convolver => &["disableNormalization", "buffer"],
            Kind::Analyser => &["fftSize", "maxDecibels", "minDecibels", "smoothingTimeConstant"],
            _ => &[],
        }
    }
}

fn this_node(cx: &mut JsContext, t: JsValue) -> JsResult<u64> {
    with_host(cx, |vm, h| node_id(vm, h, t).ok_or_else(|| vm.type_error("Illegal invocation")))
}

fn num_opt(cx: &mut JsContext, opts: JsValue, name: &str, default: f64) -> JsResult<f64> {
    if !opts.is_object() { return Ok(default); }
    let v = cx.get_named(opts, name)?;
    if v.is_undefined() { Ok(default) } else { cx.to_number(v) }
}

/// Allocates the wrapper of engine node `id` (its params, `context` and port counts as own
/// properties) and records it.
pub(crate) fn wrap_node(vm: &mut Vm, h: &mut WebHost, ctx: u64, kind: Kind, id: NodeId, proto: ObjId, io: (usize, usize), max_delay: f64, m: Mirror) -> ObjId {
    let (ctx_obj, sr) = { let c = &h.sub.audio.ctxs[&ctx]; (c.obj, c.sample_rate) };
    let (tid, obj) = new_target(vm, h, proto, Owner::Node);
    vm.temp_roots.push(JsValue::from_obj(obj));
    field(vm, obj, "context", JsValue::from_obj(ctx_obj));
    field(vm, obj, "numberOfInputs", JsValue::number(io.0 as f64));
    field(vm, obj, "numberOfOutputs", JsValue::number(io.1 as f64));
    let mut params = Vec::new();
    for (i, d) in descs(kind, sr, max_delay).into_iter().enumerate() {
        let p = new_param(vm, h, ctx, ParamTarget::Node(id, ParamIndex(i as u8)), d);
        field(vm, obj, d.name, p);
        params.push(crate::messaging_js::dyn_id(vm, p, h.sub.audio.classes.unwrap().param).unwrap_or(0));
    }
    vm.temp_roots.pop();
    let mode = if matches!(kind, Kind::StereoPanner | Kind::Panner) { ChannelCountMode::ClampedMax } else { ChannelCountMode::Max };
    let a = audio(h);
    a.ctxs.get_mut(&ctx).unwrap().nodes.insert(id, tid);
    a.nodes.insert(tid, NodeRec {
        ctx, id, kind, obj, edges: Vec::new(), params, started: false, ended: false,
        channels: (2, mode, ChannelInterpretation::Speakers), m,
    });
    obj
}

/// `ctx.createX(...)` and `new XNode(ctx, options)`.
pub(crate) fn create_node(cx: &mut JsContext, ctx: JsValue, kind: Kind, opts: JsValue, proto: Option<ObjId>) -> JsResult<JsValue> {
    let Some(cid) = with_host(cx, |vm, h| Ok(crate::audio_host::ctx_id(vm, h, ctx)))? else {
        return Err(cx.vm.type_error("the first argument must be a BaseAudioContext"));
    };
    let max_delay = num_opt(cx, opts, "maxDelayTime", 1.0)?;
    let ports = num_opt(cx, opts, if kind == Kind::Splitter { "numberOfOutputs" } else { "numberOfInputs" }, 6.0)?;
    let iir = if kind == Kind::Iir {
        let ff = cx.get_named(opts, "feedforward")?;
        let fb = cx.get_named(opts, "feedback")?;
        Some((f32s(cx, ff)?, f32s(cx, fb)?))
    } else { None };
    let source = match kind {
        Kind::ElementSource => cx.get_named(opts, "mediaElement")?,
        Kind::StreamSource => cx.get_named(opts, "mediaStream")?,
        _ => JsValue::UNDEFINED,
    };
    let mark = cx.root_mark();
    let obj = with_host(cx, |vm, h| {
        let proto = proto.unwrap_or(h.protos[kind.name()]);
        let sr = h.sub.audio.ctxs[&cid].sample_rate;
        let mut m = Mirror::default();
        let mut extra_v = JsValue::UNDEFINED;
        let spec = match kind {
            Kind::Gain => NodeSpec::Gain, Kind::Oscillator => NodeSpec::Oscillator, Kind::BufferSource => NodeSpec::AudioBufferSource,
            Kind::Constant => NodeSpec::ConstantSource, Kind::Biquad => NodeSpec::BiquadFilter, Kind::StereoPanner => NodeSpec::StereoPanner,
            Kind::Panner => NodeSpec::Panner, Kind::Compressor => NodeSpec::DynamicsCompressor, Kind::WaveShaper => NodeSpec::WaveShaper,
            Kind::Convolver => { m.normalize = true; NodeSpec::Convolver }
            Kind::Delay => NodeSpec::Delay { max_delay_time: max_delay },
            Kind::Splitter => NodeSpec::ChannelSplitter { num_outputs: ports as usize },
            Kind::Merger => NodeSpec::ChannelMerger { num_inputs: ports as usize },
            Kind::Iir => {
                let (ff, fb) = iir.unwrap();
                let (ff, fb): (Vec<f64>, Vec<f64>) = (ff.iter().map(|&v| v as f64).collect(), fb.iter().map(|&v| v as f64).collect());
                m.iir = Some(Box::new(IirFilterState::new(&ff, &fb, sr).map_err(|e| audio_err(vm, h, e))?));
                NodeSpec::IirFilter { feedforward: ff, feedback: fb }
            }
            Kind::Analyser => {
                let ring = Arc::new(AudioSampleRing::new(1, 32_768, sr as u32));
                m.analyser = Some(Box::new(AnalyserState::new(ring.clone())));
                NodeSpec::Analyser { tap_ring: ring }
            }
            Kind::ElementSource => {
                if h.sub.audio.ctxs[&cid].is_offline() { return Err(h.dom_exception(vm, "NotSupportedError", "an OfflineAudioContext has no media element sources")); }
                let el = h.node(vm, source, HostClass::Node).ok()
                    .filter(|&n| h.page.dom.element_data(n).is_some_and(|e| e.is_html("audio") || e.is_html("video")))
                    .ok_or_else(|| vm.type_error("mediaElement must be an HTMLMediaElement"))?;
                if !h.sub.audio.captured.insert(el) {
                    return Err(h.dom_exception(vm, "InvalidStateError", "this media element already has a MediaElementAudioSourceNode"));
                }
                (m.element, extra_v) = (Some(el), source);
                attach_media_element(h, el)
            }
            Kind::StreamSource => {
                let flags = h.try_id(vm, source, HostClass::EventTargetObj).and_then(|sid| {
                    let s = h.sub.audio.streams.get(&sid)?;
                    let t = h.sub.audio.tracks.get(s.tracks.first()?)?;
                    Some((s.ring.clone()?, t.enabled.clone(), t.muted.clone(), t.ended.clone()))
                });
                let Some((ring, enabled, muted, ended)) = flags else {
                    return Err(h.dom_exception(vm, "InvalidStateError", "the MediaStream has no audio track"));
                };
                extra_v = source;
                NodeSpec::MediaStreamSource { ring, enabled, muted, ended }
            }
            Kind::StreamDestination => {
                let ring = Arc::new(AudioSampleRing::new(2, 32_768, sr as u32));
                extra_v = crate::audio_js::new_stream(vm, h, Some(ring.clone()));
                NodeSpec::MediaStreamDestination { ring }
            }
            Kind::Destination => unreachable!("made with its context"),
        };
        vm.temp_roots.push(extra_v);
        let created = audio(h).ctxs.get_mut(&cid).unwrap().create_node(spec);
        let id = match created {
            Ok(id) => id,
            Err(e) => {
                vm.temp_roots.pop();
                if let Some(el) = m.element { audio(h).captured.remove(&el); }
                return Err(audio_err(vm, h, e));
            }
        };
        let io = match kind {
            Kind::Oscillator | Kind::BufferSource | Kind::Constant | Kind::ElementSource | Kind::StreamSource => (0, 1),
            Kind::StreamDestination => (1, 0),
            Kind::Splitter => (1, ports as usize),
            Kind::Merger => (ports as usize, 1),
            _ => (1, 1),
        };
        let obj = wrap_node(vm, h, cid, kind, id, proto, io, max_delay, m);
        vm.temp_roots.pop();
        set_extra(vm, obj, extra_v);
        let name = match kind { Kind::ElementSource => "mediaElement", Kind::StreamSource => "mediaStream", Kind::StreamDestination => "stream", _ => "" };
        if !name.is_empty() { field(vm, obj, name, extra_v); }
        Ok(obj)
    })?;
    let node = JsValue::from_obj(obj);
    cx.root(node);
    if opts.is_object() {
        let names: Vec<&str> = with_host(cx, |_, h| Ok(h.sub.audio.nodes.values().find(|n| n.obj == obj)
            .map(|n| n.params.iter().filter_map(|p| h.sub.audio.params.get(p).map(|p| p.desc.name)).collect()).unwrap_or_default()))?;
        for &name in kind.options().iter().chain(&names).chain(&["channelCount", "channelCountMode", "channelInterpretation"]) {
            let v = cx.get_named(opts, name)?;
            if v.is_undefined() { continue; }
            if names.contains(&name) {
                let p = cx.get_named(node, name)?;
                let n = cx.to_number(v)?;
                with_host(cx, |vm, h| set_param_value(vm, h, p, n))?;
            } else if name == "periodicWave" {
                set_periodic_wave(cx, node, v)?;
            } else if name == "disableNormalization" {
                let on = !cx.vm.truthy(v);
                let k = cx.vm.atoms.intern("normalize");
                cx.set_v(node, k, JsValue::from_bool(on))?;
            } else {
                let k = cx.vm.atoms.intern(name);
                cx.set_v(node, k, v)?;
            }
        }
    }
    cx.root_reset(mark);
    Ok(node)
}

fn with_node<R>(cx: &mut JsContext, t: JsValue, f: impl FnOnce(&mut Vm, &mut WebHost, u64) -> JsResult<R>) -> JsResult<R> {
    let id = this_node(cx, t)?;
    with_host(cx, |vm, h| f(vm, h, id))
}

/// Sends `cmd` to the node's context (a closed context ignores it).
fn node_send(vm: &mut Vm, h: &mut WebHost, id: u64, cmd: impl FnOnce(NodeId) -> GraphCommand) -> JsResult<()> {
    let (ctx, nid) = { let n = &h.sub.audio.nodes[&id]; (n.ctx, n.id) };
    let res = match audio(h).ctxs.get_mut(&ctx) { Some(c) if !c.closed() => c.send(cmd(nid)), _ => Ok(()) };
    res.map_err(|e| audio_err(vm, h, e))
}

fn connect(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = this_node(cx, t)?;
    let output = cx.to_uint32(arg(a, 1))? as u8;
    let input = cx.to_uint32(arg(a, 2))? as u8;
    let dest = arg(a, 0);
    with_host(cx, |vm, h| {
        let (ctx, nid, obj) = { let n = &h.sub.audio.nodes[&id]; (n.ctx, n.id, n.obj) };
        let n_out = own(vm, obj, "numberOfOutputs").as_number().unwrap_or(0.0) as u8;
        if output >= n_out { return Err(h.dom_exception(vm, "IndexSizeError", "output index out of range")); }
        let (target, ret) = if let Some(did) = node_id(vm, h, dest) {
            let (d_ctx, d_id, d_obj) = { let d = &h.sub.audio.nodes[&did]; (d.ctx, d.id, d.obj) };
            let n_in = own(vm, d_obj, "numberOfInputs").as_number().unwrap_or(0.0) as u8;
            if d_ctx != ctx { return Err(h.dom_exception(vm, "InvalidAccessError", "nodes belong to different contexts")); }
            if input >= n_in { return Err(h.dom_exception(vm, "IndexSizeError", "input index out of range")); }
            (EdgeTarget::NodeInput { node: d_id, input }, dest)
        } else if let Some(p) = h.sub.audio.classes.and_then(|c| crate::messaging_js::dyn_id(vm, dest, c.param)).and_then(|p| h.sub.audio.params.get(&p)) {
            if p.ctx != ctx { return Err(h.dom_exception(vm, "InvalidAccessError", "the AudioParam belongs to another context")); }
            match p.target {
                ParamTarget::Node(node, param) => (EdgeTarget::Param { node, param }, JsValue::UNDEFINED),
                ParamTarget::Listener(_) => return Err(h.dom_exception(vm, "NotSupportedError", "AudioListener params take no connections")),
            }
        } else {
            return Err(vm.type_error("connect() needs an AudioNode or AudioParam"));
        };
        let edge = GraphEdge { src_node: nid, src_output: output, target };
        if h.sub.audio.nodes[&id].edges.contains(&edge) { return Ok(ret); }
        let res = audio(h).ctxs.get_mut(&ctx).map_or(Ok(()), |c| if c.closed() { Ok(()) } else { c.connect(edge) });
        res.map_err(|e| audio_err(vm, h, e))?;
        audio(h).nodes.get_mut(&id).unwrap().edges.push(edge);
        Ok(ret)
    })
}

fn disconnect(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = this_node(cx, t)?;
    let first = arg(a, 0);
    let (out, inp) = (if a.len() > 1 { Some(cx.to_uint32(a[1])? as u8) } else { None }, if a.len() > 2 { Some(cx.to_uint32(a[2])? as u8) } else { None });
    let out_only = if first.is_number() { Some(cx.to_uint32(first)? as u8) } else { None };
    with_host(cx, |vm, h| {
        let dest = if first.is_undefined() || out_only.is_some() { None } else if let Some(d) = node_id(vm, h, first) {
            Some(Err(h.sub.audio.nodes[&d].id))
        } else if let Some(p) = h.sub.audio.classes.and_then(|c| crate::messaging_js::dyn_id(vm, first, c.param)).and_then(|p| h.sub.audio.params.get(&p)) {
            match p.target { ParamTarget::Node(n, i) => Some(Ok((n, i))), ParamTarget::Listener(_) => return Ok(JsValue::UNDEFINED) }
        } else { return Err(vm.type_error("disconnect() takes an AudioNode, an AudioParam or an output index")) };
        let n = &h.sub.audio.nodes[&id];
        let ctx = n.ctx;
        let (gone, kept): (Vec<GraphEdge>, Vec<GraphEdge>) = n.edges.iter().partition(|e| {
            let o = out_only.or(out).is_none_or(|o| e.src_output == o);
            o && match (dest, e.target) {
                (None, _) => true,
                (Some(Err(d)), EdgeTarget::NodeInput { node, input }) => node == d && inp.is_none_or(|i| i == input),
                (Some(Ok((pn, pi))), EdgeTarget::Param { node, param }) => node == pn && param == pi,
                _ => false,
            }
        });
        if (dest.is_some() || out_only.is_some()) && gone.is_empty() {
            return Err(h.dom_exception(vm, "InvalidAccessError", "no such connection"));
        }
        if let Some(c) = audio(h).ctxs.get_mut(&ctx).filter(|c| !c.closed()) { for e in &gone { c.disconnect(*e); } }
        audio(h).nodes.get_mut(&id).unwrap().edges = kept;
        Ok(JsValue::UNDEFINED)
    })
}

fn set_channels(cx: &mut JsContext, t: JsValue, count: Option<f64>, mode: Option<ChannelCountMode>, interp: Option<ChannelInterpretation>) -> JsResult<JsValue> {
    with_node(cx, t, |vm, h, id| {
        let n = &h.sub.audio.nodes[&id];
        let max = if n.kind == Kind::Destination { 32 } else if matches!(n.kind, Kind::Panner | Kind::StereoPanner) { 2 } else { 32 };
        if let Some(c) = count { if !(1.0..=max as f64).contains(&c) { return Err(h.dom_exception(vm, "NotSupportedError", "channelCount out of range")); } }
        let fixed = n.kind == Kind::Splitter;
        if fixed && (count.is_some_and(|c| c as usize != n.channels.0) || mode.is_some_and(|m| m != n.channels.1)) {
            return Err(h.dom_exception(vm, "InvalidStateError", "this node's channel configuration is fixed"));
        }
        let channel_count = count.map(|c| c as usize);
        node_send(vm, h, id, |node| GraphCommand::SetChannelConfig { node, channel_count, mode, interpretation: interp })?;
        let ch = &mut audio(h).nodes.get_mut(&id).unwrap().channels;
        if let Some(c) = channel_count { ch.0 = c; }
        if let Some(m) = mode { ch.1 = m; }
        if let Some(i) = interp { ch.2 = i; }
        Ok(JsValue::UNDEFINED)
    })
}

fn start(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = this_node(cx, t)?;
    let num = |cx: &mut JsContext, i: usize| -> JsResult<Option<f64>> { if a.get(i).is_none_or(|v| v.is_undefined()) { Ok(None) } else { Ok(Some(cx.to_number(a[i])?)) } };
    let (when, offset, duration) = (num(cx, 0)?.unwrap_or(0.0), num(cx, 1)?, num(cx, 2)?);
    if !when.is_finite() || when < 0.0 { return Err(cx.vm.range_error("start time must be a non-negative number")); }
    with_host(cx, |vm, h| {
        let n = &h.sub.audio.nodes[&id];
        if n.started { return Err(h.dom_exception(vm, "InvalidStateError", "a source node starts only once")); }
        if n.kind == Kind::BufferSource {
            let buf = extra(vm, n.obj);
            let data = crate::audio_js::snapshot(vm, h, buf);
            node_send(vm, h, id, |node| GraphCommand::SetBufferSourceBuffer { node, buffer: data })?;
        }
        node_send(vm, h, id, |node| GraphCommand::SourceStart { node, when, offset, duration })?;
        audio(h).nodes.get_mut(&id).unwrap().started = true;
        Ok(JsValue::UNDEFINED)
    })
}

fn set_periodic_wave(cx: &mut JsContext, t: JsValue, wave: JsValue) -> JsResult<JsValue> {
    with_node(cx, t, |vm, h, id| {
        let w = h.sub.audio.classes.and_then(|c| crate::messaging_js::dyn_id(vm, wave, c.wave)).and_then(|w| h.sub.audio.waves.get(&w).cloned())
            .ok_or_else(|| vm.type_error("setPeriodicWave needs a PeriodicWave"))?;
        node_send(vm, h, id, |node| GraphCommand::SetOscillatorWave { node, wave: w })?;
        audio(h).nodes.get_mut(&id).unwrap().m.osc_type = OscillatorType::Custom;
        Ok(JsValue::UNDEFINED)
    })
}

fn str_v(cx: &mut JsContext, s: &str) -> JsResult<JsValue> { Ok(cx.vm.new_string(s)) }

fn typed_len(vm: &Vm, v: JsValue) -> usize {
    match v.as_obj().map(|o| &vm.heap.obj(o).kind) { Some(ObjectKind::TypedArray { len, .. }) => *len, _ => 0 }
}

/// `getFrequencyResponse(frequencyHz, magResponse, phaseResponse)` for biquad and IIR filters.
fn frequency_response(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = this_node(cx, t)?;
    let freqs = f32s(cx, arg(a, 0))?;
    with_host(cx, |vm, h| {
        let (fl, ml, pl) = (freqs.len(), typed_len(vm, arg(a, 1)), typed_len(vm, arg(a, 2)));
        if f32_view(vm, arg(a, 1)).is_none() || f32_view(vm, arg(a, 2)).is_none() { return Err(vm.type_error("responses must be Float32Arrays")); }
        if fl != ml || fl != pl { return Err(h.dom_exception(vm, "InvalidAccessError", "the three arrays must have the same length")); }
        let (mut mag, mut phase) = (vec![0.0f32; fl], vec![0.0f32; fl]);
        let n = &h.sub.audio.nodes[&id];
        let sr = h.sub.audio.ctxs.get(&n.ctx).map_or(48_000.0, |c| c.sample_rate);
        if let Some(iir) = &n.m.iir {
            iir.get_frequency_response(&freqs, &mut mag, &mut phase).map_err(|e| audio_err(vm, h, e))?;
        } else {
            let v = |i: usize| n.params.get(i).and_then(|p| h.sub.audio.params.get(p)).map_or(0.0, |p| p.value as f64);
            BiquadFilterState::frequency_response_for(n.m.filter, v(0), v(1), v(2), v(3), sr as f64, &freqs, &mut mag, &mut phase);
        }
        write_typed(vm, arg(a, 1), &mag, &[]);
        write_typed(vm, arg(a, 2), &phase, &[]);
        Ok(JsValue::UNDEFINED)
    })
}

fn panner_get(cx: &mut JsContext, t: JsValue, f: fn(&PannerConfig) -> f64) -> JsResult<JsValue> {
    with_node(cx, t, |_, h, id| Ok(JsValue::number(f(&h.sub.audio.nodes[&id].m.panner))))
}

fn panner_set(cx: &mut JsContext, t: JsValue, a: &[JsValue], f: fn(&mut PannerConfig, f64)) -> JsResult<JsValue> {
    let v = cx.to_number(arg(a, 0))?;
    with_node(cx, t, |vm, h, id| {
        let mut cfg = h.sub.audio.nodes[&id].m.panner;
        f(&mut cfg, v);
        cfg.validate().map_err(|e| audio_err(vm, h, e))?;
        node_send(vm, h, id, |node| GraphCommand::SetPannerConfig { node, config: cfg })?;
        audio(h).nodes.get_mut(&id).unwrap().m.panner = cfg;
        Ok(JsValue::UNDEFINED)
    })
}

macro_rules! panner_attr {
    ($vm:expr, $p:expr, $name:literal, $f:ident) => {
        accessor($vm, $p, $name, Some(|cx, t, _| panner_get(cx, t, |c| c.$f)), Some(|cx, t, a| panner_set(cx, t, a, |c, v| c.$f = v)));
    };
}

/// Sets three params of a node (`setPosition`, `setOrientation`) from `first..first+3`.
fn set_three(cx: &mut JsContext, t: JsValue, a: &[JsValue], first: usize) -> JsResult<JsValue> {
    let id = this_node(cx, t)?;
    let vals = [cx.to_number(arg(a, 0))?, cx.to_number(arg(a, 1))?, cx.to_number(arg(a, 2))?];
    with_host(cx, |vm, h| {
        let obj = h.sub.audio.nodes[&id].obj;
        let names = ["positionX", "positionY", "positionZ", "orientationX", "orientationY", "orientationZ"];
        for (i, v) in vals.into_iter().enumerate() {
            let p = own(vm, obj, names[first + i]);
            set_param_value(vm, h, p, v)?;
        }
        Ok(JsValue::UNDEFINED)
    })
}

fn analyser<R>(cx: &mut JsContext, t: JsValue, f: impl FnOnce(&mut Vm, &mut AnalyserState) -> Result<R, AudioError>) -> JsResult<R> {
    with_node(cx, t, |vm, h, id| {
        let n = audio(h).nodes.get_mut(&id).unwrap();
        let st = n.m.analyser.as_mut().ok_or_else(|| vm.type_error("Illegal invocation"))?;
        f(vm, st).map_err(|e| audio_err(vm, h, e))
    })
}

fn buffer_setter(cx: &mut JsContext, t: JsValue, v: JsValue, convolver: bool) -> JsResult<JsValue> {
    with_node(cx, t, |vm, h, id| {
        let n = &h.sub.audio.nodes[&id];
        let (obj, normalize, ctx) = (n.obj, n.m.normalize, n.ctx);
        let data = if v.is_null() || v.is_undefined() { None } else {
            let d = crate::audio_js::snapshot(vm, h, v).ok_or_else(|| vm.type_error("buffer must be an AudioBuffer"))?;
            Some(d)
        };
        if !convolver {
            if data.is_some() && !extra(vm, obj).is_null() && !extra(vm, obj).is_undefined() {
                return Err(h.dom_exception(vm, "InvalidStateError", "the buffer was already set"));
            }
            node_send(vm, h, id, |node| GraphCommand::SetBufferSourceBuffer { node, buffer: data.clone() })?;
        } else {
            let sr = h.sub.audio.ctxs.get(&ctx).map_or(48_000.0, |c| c.sample_rate);
            let ir = match &data {
                Some(d) if (d.sample_rate() - sr).abs() > 0.5 => return Err(h.dom_exception(vm, "NotSupportedError", "the buffer's sample rate differs from the context's")),
                Some(d) => Some(Box::new(ConvolverIr::from_buffer(d, normalize, h.config.audio_limits.max_convolver_frames).map_err(|e| audio_err(vm, h, e))?)),
                None => None,
            };
            node_send(vm, h, id, |node| GraphCommand::SetConvolverIr { node, ir })?;
        }
        set_extra(vm, obj, if data.is_some() { v } else { JsValue::NULL });
        Ok(JsValue::UNDEFINED)
    })
}

fn get_extra(cx: &mut JsContext, t: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    with_node(cx, t, |vm, h, id| { let v = extra(vm, h.sub.audio.nodes[&id].obj); Ok(if v.is_undefined() { JsValue::NULL } else { v }) })
}

pub(crate) fn install(vm: &mut Vm, h: &mut WebHost) {
    let node = define_interface(vm, h, "AudioNode", "EventTarget", illegal);
    method(vm, node, "connect", 1, connect);
    method(vm, node, "disconnect", 0, disconnect);
    accessor(vm, node, "channelCount", Some(|cx, t, _| with_node(cx, t, |_, h, id| Ok(JsValue::number(h.sub.audio.nodes[&id].channels.0 as f64)))),
        Some(|cx, t, a| { let c = cx.to_number(arg(a, 0))?; set_channels(cx, t, Some(c), None, None) }));
    accessor(vm, node, "channelCountMode", Some(|cx, t, _| {
        let m = with_node(cx, t, |_, h, id| Ok(h.sub.audio.nodes[&id].channels.1))?;
        str_v(cx, m.as_str())
    }), Some(|cx, t, a| {
        let m = match &*cx.to_string(arg(a, 0))? { "max" => ChannelCountMode::Max, "clamped-max" => ChannelCountMode::ClampedMax, "explicit" => ChannelCountMode::Explicit, _ => return Ok(JsValue::UNDEFINED) };
        set_channels(cx, t, None, Some(m), None)
    }));
    accessor(vm, node, "channelInterpretation", Some(|cx, t, _| {
        let i = with_node(cx, t, |_, h, id| Ok(h.sub.audio.nodes[&id].channels.2))?;
        str_v(cx, i.as_str())
    }), Some(|cx, t, a| {
        let i = match &*cx.to_string(arg(a, 0))? { "speakers" => ChannelInterpretation::Speakers, "discrete" => ChannelInterpretation::Discrete, _ => return Ok(JsValue::UNDEFINED) };
        set_channels(cx, t, None, None, Some(i))
    }));

    let dest = define_interface(vm, h, "AudioDestinationNode", "AudioNode", illegal);
    accessor(vm, dest, "maxChannelCount", Some(|cx, t, _| with_node(cx, t, |_, h, id| {
        let ctx = h.sub.audio.nodes[&id].ctx;
        Ok(JsValue::number(h.sub.audio.ctxs.get(&ctx).map_or(2.0, |c| match &c.engine {
            crate::audio_host::Engine::Offline { eng, .. } => eng.number_of_channels() as f64,
            _ => 2.0,
        })))
    })), None);

    let sched = define_interface(vm, h, "AudioScheduledSourceNode", "AudioNode", illegal);
    method(vm, sched, "start", 0, start);
    method(vm, sched, "stop", 0, |cx, t, a| {
        let when = if arg(a, 0).is_undefined() { 0.0 } else { cx.to_number(a[0])? };
        if !when.is_finite() || when < 0.0 { return Err(cx.vm.range_error("stop time must be a non-negative number")); }
        with_node(cx, t, |vm, h, id| {
            if !h.sub.audio.nodes[&id].started { return Err(h.dom_exception(vm, "InvalidStateError", "stop() before start()")); }
            node_send(vm, h, id, |node| GraphCommand::SourceStop { node, when })?;
            Ok(JsValue::UNDEFINED)
        })
    });
    accessor(vm, sched, "onended", Some(|cx, t, _| idl(cx, t, "ended", None)), Some(|cx, t, a| idl(cx, t, "ended", Some(arg(a, 0)))));

    for (kind, parent) in [(Kind::Gain, "AudioNode"), (Kind::Oscillator, "AudioScheduledSourceNode"), (Kind::BufferSource, "AudioScheduledSourceNode"),
        (Kind::Constant, "AudioScheduledSourceNode"), (Kind::Biquad, "AudioNode"), (Kind::Iir, "AudioNode"), (Kind::Delay, "AudioNode"),
        (Kind::StereoPanner, "AudioNode"), (Kind::Panner, "AudioNode"), (Kind::Compressor, "AudioNode"), (Kind::WaveShaper, "AudioNode"),
        (Kind::Convolver, "AudioNode"), (Kind::Splitter, "AudioNode"), (Kind::Merger, "AudioNode"), (Kind::Analyser, "AudioNode"),
        (Kind::ElementSource, "AudioNode"), (Kind::StreamSource, "AudioNode"), (Kind::StreamDestination, "AudioNode")] {
        let ctor: makepad_js::vm::NativeCallback = match kind {
            Kind::Gain => |cx, _, a| construct(cx, a, Kind::Gain), Kind::Oscillator => |cx, _, a| construct(cx, a, Kind::Oscillator),
            Kind::BufferSource => |cx, _, a| construct(cx, a, Kind::BufferSource), Kind::Constant => |cx, _, a| construct(cx, a, Kind::Constant),
            Kind::Biquad => |cx, _, a| construct(cx, a, Kind::Biquad), Kind::Iir => |cx, _, a| construct(cx, a, Kind::Iir),
            Kind::Delay => |cx, _, a| construct(cx, a, Kind::Delay), Kind::StereoPanner => |cx, _, a| construct(cx, a, Kind::StereoPanner),
            Kind::Panner => |cx, _, a| construct(cx, a, Kind::Panner), Kind::Compressor => |cx, _, a| construct(cx, a, Kind::Compressor),
            Kind::WaveShaper => |cx, _, a| construct(cx, a, Kind::WaveShaper), Kind::Convolver => |cx, _, a| construct(cx, a, Kind::Convolver),
            Kind::Splitter => |cx, _, a| construct(cx, a, Kind::Splitter), Kind::Merger => |cx, _, a| construct(cx, a, Kind::Merger),
            Kind::Analyser => |cx, _, a| construct(cx, a, Kind::Analyser), Kind::ElementSource => |cx, _, a| construct(cx, a, Kind::ElementSource),
            Kind::StreamSource => |cx, _, a| construct(cx, a, Kind::StreamSource), _ => |cx, _, a| construct(cx, a, Kind::StreamDestination),
        };
        define_interface(vm, h, kind.name(), parent, ctor);
    }
    install_node_attrs(vm, h);
}

/// `new XNode(context, options)`.
fn construct(cx: &mut JsContext, a: &[JsValue], kind: Kind) -> JsResult<JsValue> {
    let proto = crate::messaging_js::new_proto(cx, kind.name())?;
    create_node(cx, arg(a, 0), kind, arg(a, 1), Some(proto))
}

fn install_node_attrs(vm: &mut Vm, h: &mut WebHost) {
    let p = h.protos["OscillatorNode"];
    accessor(vm, p, "type", Some(|cx, t, _| { let o = with_node(cx, t, |_, h, id| Ok(h.sub.audio.nodes[&id].m.osc_type))?; str_v(cx, o.as_str()) }),
        Some(|cx, t, a| {
            let ty = match &*cx.to_string(arg(a, 0))? {
                "sine" => OscillatorType::Sine, "square" => OscillatorType::Square, "sawtooth" => OscillatorType::Sawtooth,
                "triangle" => OscillatorType::Triangle, "custom" => OscillatorType::Custom, _ => return Ok(JsValue::UNDEFINED),
            };
            with_node(cx, t, |vm, h, id| {
                if ty == OscillatorType::Custom { return Err(h.dom_exception(vm, "InvalidStateError", "use setPeriodicWave() for a custom type")); }
                node_send(vm, h, id, |node| GraphCommand::SetOscillatorType { node, osc_type: ty })?;
                audio(h).nodes.get_mut(&id).unwrap().m.osc_type = ty;
                Ok(JsValue::UNDEFINED)
            })
        }));
    method(vm, p, "setPeriodicWave", 1, |cx, t, a| set_periodic_wave(cx, t, arg(a, 0)));

    let p = h.protos["AudioBufferSourceNode"];
    accessor(vm, p, "buffer", Some(get_extra), Some(|cx, t, a| buffer_setter(cx, t, arg(a, 0), false)));
    fn set_loop(cx: &mut JsContext, t: JsValue, f: impl FnOnce(&mut (bool, f64, f64))) -> JsResult<JsValue> {
        with_node(cx, t, |vm, h, id| {
            let mut l = h.sub.audio.nodes[&id].m.looping;
            f(&mut l);
            node_send(vm, h, id, |node| GraphCommand::SetBufferSourceLoop { node, loop_enabled: l.0, loop_start: l.1, loop_end: l.2 })?;
            audio(h).nodes.get_mut(&id).unwrap().m.looping = l;
            Ok(JsValue::UNDEFINED)
        })
    }
    accessor(vm, p, "loop", Some(|cx, t, _| with_node(cx, t, |_, h, id| Ok(JsValue::from_bool(h.sub.audio.nodes[&id].m.looping.0)))),
        Some(|cx, t, a| { let on = cx.vm.truthy(arg(a, 0)); set_loop(cx, t, |l| l.0 = on) }));
    accessor(vm, p, "loopStart", Some(|cx, t, _| with_node(cx, t, |_, h, id| Ok(JsValue::number(h.sub.audio.nodes[&id].m.looping.1)))),
        Some(|cx, t, a| { let v = cx.to_number(arg(a, 0))?; set_loop(cx, t, |l| l.1 = v) }));
    accessor(vm, p, "loopEnd", Some(|cx, t, _| with_node(cx, t, |_, h, id| Ok(JsValue::number(h.sub.audio.nodes[&id].m.looping.2)))),
        Some(|cx, t, a| { let v = cx.to_number(arg(a, 0))?; set_loop(cx, t, |l| l.2 = v) }));

    let p = h.protos["BiquadFilterNode"];
    accessor(vm, p, "type", Some(|cx, t, _| { let f = with_node(cx, t, |_, h, id| Ok(h.sub.audio.nodes[&id].m.filter))?; str_v(cx, f.as_str()) }),
        Some(|cx, t, a| {
            let s = cx.to_string(arg(a, 0))?;
            let all = [BiquadFilterType::Lowpass, BiquadFilterType::Highpass, BiquadFilterType::Bandpass, BiquadFilterType::Lowshelf,
                BiquadFilterType::Highshelf, BiquadFilterType::Peaking, BiquadFilterType::Notch, BiquadFilterType::Allpass];
            let Some(ty) = all.into_iter().find(|f| f.as_str() == &*s) else { return Ok(JsValue::UNDEFINED) };
            with_node(cx, t, |vm, h, id| {
                node_send(vm, h, id, |node| GraphCommand::SetBiquadType { node, filter_type: ty })?;
                audio(h).nodes.get_mut(&id).unwrap().m.filter = ty;
                Ok(JsValue::UNDEFINED)
            })
        }));
    method(vm, p, "getFrequencyResponse", 3, frequency_response);
    method(vm, h.protos["IIRFilterNode"], "getFrequencyResponse", 3, frequency_response);

    let p = h.protos["PannerNode"];
    panner_attr!(vm, p, "refDistance", ref_distance);
    panner_attr!(vm, p, "maxDistance", max_distance);
    panner_attr!(vm, p, "rolloffFactor", rolloff_factor);
    panner_attr!(vm, p, "coneInnerAngle", cone_inner_angle);
    panner_attr!(vm, p, "coneOuterAngle", cone_outer_angle);
    panner_attr!(vm, p, "coneOuterGain", cone_outer_gain);
    fn set_model(cx: &mut JsContext, t: JsValue, f: impl FnOnce(&mut PannerConfig, &str) -> bool, v: JsValue) -> JsResult<JsValue> {
        let s = cx.to_string(v)?;
        with_node(cx, t, |vm, h, id| {
            let mut cfg = h.sub.audio.nodes[&id].m.panner;
            if !f(&mut cfg, &s) { return Ok(JsValue::UNDEFINED); }
            node_send(vm, h, id, |node| GraphCommand::SetPannerConfig { node, config: cfg })?;
            audio(h).nodes.get_mut(&id).unwrap().m.panner = cfg;
            Ok(JsValue::UNDEFINED)
        })
    }
    accessor(vm, p, "panningModel", Some(|cx, t, _| { let c = with_node(cx, t, |_, h, id| Ok(h.sub.audio.nodes[&id].m.panner))?; str_v(cx, c.panning_model.as_str()) }),
        Some(|cx, t, a| set_model(cx, t, |c, s| { c.panning_model = match s { "equalpower" => PanningModel::EqualPower, "HRTF" => PanningModel::Hrtf, _ => return false }; true }, arg(a, 0))));
    accessor(vm, p, "distanceModel", Some(|cx, t, _| { let c = with_node(cx, t, |_, h, id| Ok(h.sub.audio.nodes[&id].m.panner))?; str_v(cx, c.distance_model.as_str()) }),
        Some(|cx, t, a| set_model(cx, t, |c, s| { c.distance_model = match s { "linear" => DistanceModel::Linear, "inverse" => DistanceModel::Inverse, "exponential" => DistanceModel::Exponential, _ => return false }; true }, arg(a, 0))));
    method(vm, p, "setPosition", 3, |cx, t, a| set_three(cx, t, a, 0));
    method(vm, p, "setOrientation", 3, |cx, t, a| set_three(cx, t, a, 3));

    accessor(vm, h.protos["DynamicsCompressorNode"], "reduction", Some(|cx, t, _| with_node(cx, t, |_, h, id| {
        let n = &h.sub.audio.nodes[&id];
        let (ctx, nid) = (n.ctx, n.id);
        let r = audio(h).ctxs.get_mut(&ctx).and_then(|c| c.offline_graph()).and_then(|g| match g.node_mut(nid).map(|n| &n.kind) {
            Some(makepad_web_audio::NodeKind::DynamicsCompressor(c)) => Some(c.reduction_db()),
            _ => None,
        });
        Ok(JsValue::number(f64::from(r.unwrap_or(0.0))))
    })), None);

    let p = h.protos["WaveShaperNode"];
    accessor(vm, p, "curve", Some(get_extra), Some(|cx, t, a| {
        let v = arg(a, 0);
        let curve = if v.is_null() || v.is_undefined() { None } else {
            if with_host(cx, |vm, _| Ok(f32_view(vm, v).is_none()))? { return Err(cx.vm.type_error("curve must be a Float32Array")); }
            Some(f32s(cx, v)?)
        };
        with_node(cx, t, |vm, h, id| {
            if curve.as_ref().is_some_and(|c| c.len() < 2) { return Err(h.dom_exception(vm, "InvalidStateError", "a curve needs at least 2 values")); }
            let curve: Option<Arc<[f32]>> = curve.map(Into::into);
            node_send(vm, h, id, |node| GraphCommand::SetWaveShaperCurve { node, curve })?;
            set_extra(vm, h.sub.audio.nodes[&id].obj, v);
            Ok(JsValue::UNDEFINED)
        })
    }));
    accessor(vm, p, "oversample", Some(|cx, t, _| { let o = with_node(cx, t, |_, h, id| Ok(h.sub.audio.nodes[&id].m.oversample))?; str_v(cx, o.as_str()) }),
        Some(|cx, t, a| {
            let o = match &*cx.to_string(arg(a, 0))? { "none" => OverSampleType::None, "2x" => OverSampleType::TwoX, "4x" => OverSampleType::FourX, _ => return Ok(JsValue::UNDEFINED) };
            with_node(cx, t, |vm, h, id| {
                node_send(vm, h, id, |node| GraphCommand::SetWaveShaperOversample { node, oversample: o })?;
                audio(h).nodes.get_mut(&id).unwrap().m.oversample = o;
                Ok(JsValue::UNDEFINED)
            })
        }));

    let p = h.protos["ConvolverNode"];
    accessor(vm, p, "buffer", Some(get_extra), Some(|cx, t, a| buffer_setter(cx, t, arg(a, 0), true)));
    accessor(vm, p, "normalize", Some(|cx, t, _| with_node(cx, t, |_, h, id| Ok(JsValue::from_bool(h.sub.audio.nodes[&id].m.normalize)))),
        Some(|cx, t, a| { let on = cx.vm.truthy(arg(a, 0)); with_node(cx, t, |_, h, id| { audio(h).nodes.get_mut(&id).unwrap().m.normalize = on; Ok(JsValue::UNDEFINED) }) }));

    let p = h.protos["AnalyserNode"];
    accessor(vm, p, "fftSize", Some(|cx, t, _| analyser(cx, t, |_, s| Ok(JsValue::number(s.fft_size() as f64)))),
        Some(|cx, t, a| { let v = cx.to_uint32(arg(a, 0))?; analyser(cx, t, |_, s| s.set_fft_size(v as usize).map(|_| JsValue::UNDEFINED)) }));
    accessor(vm, p, "frequencyBinCount", Some(|cx, t, _| analyser(cx, t, |_, s| Ok(JsValue::number(s.frequency_bin_count() as f64)))), None);
    accessor(vm, p, "minDecibels", Some(|cx, t, _| analyser(cx, t, |_, s| Ok(JsValue::number(s.min_decibels())))),
        Some(|cx, t, a| { let v = cx.to_number(arg(a, 0))?; analyser(cx, t, |_, s| s.set_min_decibels(v).map(|_| JsValue::UNDEFINED)) }));
    accessor(vm, p, "maxDecibels", Some(|cx, t, _| analyser(cx, t, |_, s| Ok(JsValue::number(s.max_decibels())))),
        Some(|cx, t, a| { let v = cx.to_number(arg(a, 0))?; analyser(cx, t, |_, s| s.set_max_decibels(v).map(|_| JsValue::UNDEFINED)) }));
    accessor(vm, p, "smoothingTimeConstant", Some(|cx, t, _| analyser(cx, t, |_, s| Ok(JsValue::number(s.smoothing_time_constant())))),
        Some(|cx, t, a| { let v = cx.to_number(arg(a, 0))?; analyser(cx, t, |_, s| s.set_smoothing_time_constant(v).map(|_| JsValue::UNDEFINED)) }));
    method(vm, p, "getFloatTimeDomainData", 1, |cx, t, a| analyser(cx, t, |vm, s| {
        let mut out = vec![0.0f32; typed_len(vm, arg(a, 0)).min(s.fft_size())];
        s.get_float_time_domain_data(&mut out);
        write_typed(vm, arg(a, 0), &out, &[]);
        Ok(JsValue::UNDEFINED)
    }));
    method(vm, p, "getFloatFrequencyData", 1, |cx, t, a| analyser(cx, t, |vm, s| {
        let mut out = vec![0.0f32; typed_len(vm, arg(a, 0)).min(s.frequency_bin_count())];
        s.get_float_frequency_data(&mut out);
        write_typed(vm, arg(a, 0), &out, &[]);
        Ok(JsValue::UNDEFINED)
    }));
    method(vm, p, "getByteTimeDomainData", 1, |cx, t, a| analyser(cx, t, |vm, s| {
        let mut out = vec![0u8; typed_len(vm, arg(a, 0)).min(s.fft_size())];
        s.get_byte_time_domain_data(&mut out);
        write_typed(vm, arg(a, 0), &[], &out);
        Ok(JsValue::UNDEFINED)
    }));
    method(vm, p, "getByteFrequencyData", 1, |cx, t, a| analyser(cx, t, |vm, s| {
        let mut out = vec![0u8; typed_len(vm, arg(a, 0)).min(s.frequency_bin_count())];
        s.get_byte_frequency_data(&mut out);
        write_typed(vm, arg(a, 0), &[], &out);
        Ok(JsValue::UNDEFINED)
    }));
}
