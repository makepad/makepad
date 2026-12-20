//! `ScriptProcessorNode` and `AudioProcessingEvent`: a worklet-kind graph node whose blocks the
//! page processes in `audioprocess` events. An offline context waits for each block's event, a
//! realtime one plays silence for a block the page was late with.

use super::*;
use crate::events_js::event_handlers;
use crate::audio_host::{set_slot, slot_attributes, Mirror, ScriptRec};
use crate::audio_nodes_js::wrap_node;
use crate::events_js::{dispatch, LiveEvent};
use makepad_web_audio::script_processor::{script_processor, ScriptBlock};
use makepad_web_audio::{ChannelCountMode, ChannelInterpretation, GraphCommand, NodeSpec, MAX_CHANNELS};

const MIN_BUFFER: usize = 256;
const MAX_BUFFER: usize = 16_384;

/// `createScriptProcessor(bufferSize = 0, numberOfInputChannels = 2, numberOfOutputChannels = 2)`.
pub(super) fn create(cx: &mut JsContext, t: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let id = this_ctx(cx, t)?;
    let mut number = |i: usize, default: u32| if arg(a, i).is_undefined() { Ok(default) } else { cx.to_uint32(a[i]) };
    let (size, inputs, outputs) = (number(0, 0)? as usize, number(1, 2)? as usize, number(2, 2)? as usize);
    let obj = with_host(cx, |vm, h| {
        let quantum = h.sub.audio.ctxs[&id].quantum;
        let valid = |n: usize| n.is_power_of_two() && (MIN_BUFFER..=MAX_BUFFER).contains(&n);
        // Zero leaves the choice to us: about 40 ms at 48 kHz, a whole number of quanta.
        let size = if size != 0 { size } else {
            (11..=14).map(|p| 1 << p).find(|n| n % quantum == 0).unwrap_or(2_048)
        };
        if !valid(size) || inputs > MAX_CHANNELS || outputs > MAX_CHANNELS || inputs + outputs == 0 {
            return Err(h.dom_exception(vm, "IndexSizeError", "invalid ScriptProcessorNode buffer size or channel count"));
        }
        if size % quantum != 0 {
            return Err(h.dom_exception(vm, "NotSupportedError", "bufferSize must be a multiple of the render quantum"));
        }
        let proto = h.proto(vm, "ScriptProcessorNode");
        let scratch = h.fresh_id();
        let limits = h.config.audio_limits;
        let c = audio(h).ctxs.get_mut(&id).unwrap();
        let ready = match &mut c.engine { Engine::Offline { eng, .. } => Some(eng.yield_flag()), Engine::Live { .. } => None };
        let (processor, io) = script_processor(size, inputs, outputs, ready);
        let spec = NodeSpec::Worklet { number_of_inputs: 1, output_channels: vec![outputs.max(1)], parameters: Vec::new(), processor };
        // As for any node, a closed context still constructs one that never renders.
        let node = if c.closed() {
            makepad_web_audio::AudioGraph::new(c.sample_rate, 1, limits, None, None).add_node(spec)
                .map(|_| NodeId(u32::MAX - (scratch as u32 & 0x7fff_ffff)))
        } else { c.create_node(spec) };
        let node = node.map_err(|e| audio_err(vm, h, e))?;
        let obj = wrap_node(vm, h, id, Kind::ScriptProcessor, node, proto, (1, 1), 0.0, Mirror::default());
        vm.temp_roots.push(JsValue::from_obj(obj));
        set_slot(vm, h, obj, "bufferSize", JsValue::number(size as f64));
        let channel_count = inputs.max(1);
        let c = audio(h).ctxs.get_mut(&id).unwrap();
        if !c.closed() {
            let sent = c.send(GraphCommand::SetChannelConfig {
                node, channel_count: Some(channel_count), mode: Some(ChannelCountMode::Explicit),
                interpretation: Some(ChannelInterpretation::Speakers),
            });
            sent.map_err(|e| audio_err(vm, h, e))?;
        }
        let a = audio(h);
        let tid = a.ctxs[&id].nodes[&node];
        a.nodes.get_mut(&tid).unwrap().channels = (inputs, ChannelCountMode::Explicit, ChannelInterpretation::Speakers);
        a.scripts.insert(tid, ScriptRec { ctx: id, obj, io, size });
        vm.temp_roots.pop();
        Ok(obj)
    })?;
    Ok(JsValue::from_obj(obj))
}

/// Fires `audioprocess` for one collected block and returns its output to the renderer.
pub(crate) fn deliver(cx: &mut JsContext, node: u64, block: Box<ScriptBlock>) -> JsResult<()> {
    let mut block = block;
    let prepared = with_host(cx, |vm, h| {
        let Some(rec) = h.sub.audio.scripts.get(&node) else { return Ok(None) };
        let (cid, obj, size) = (rec.ctx, rec.obj, rec.size);
        let Some(c) = h.sub.audio.ctxs.get(&cid).filter(|c| !c.closed()) else { return Ok(None) };
        let rate = c.sample_rate;
        let playback = (block.start_frame + 2 * size as u64) as f64 / f64::from(rate);
        let data = |mut channels: Vec<Vec<f32>>| {
            if channels.is_empty() { channels.push(vec![0.0; size]); }
            AudioBufferData::from_planar(rate, channels).expect("validated script processor block")
        };
        let input = new_buffer(vm, h, data(block.input.clone()))?;
        vm.temp_roots.push(input);
        let output = new_buffer(vm, h, data(vec![vec![0.0; size]; block.output.len()]));
        vm.temp_roots.pop();
        let output = output?;
        vm.temp_roots.push(input);
        vm.temp_roots.push(output);
        let ev = h.new_event(vm, "AudioProcessingEvent", LiveEvent::new("audioprocess", false, false, JsValue::UNDEFINED)).1;
        if let Some(o) = ev.as_obj() {
            set_slot(vm, h, o, "playbackTime", JsValue::number(playback));
            set_slot(vm, h, o, "inputBuffer", input);
            set_slot(vm, h, o, "outputBuffer", output);
        }
        vm.temp_roots.pop();
        vm.temp_roots.pop();
        Ok(Some((obj, ev, output)))
    });
    let (obj, ev, output) = match prepared {
        Ok(Some(ready)) => ready,
        Ok(None) => return Ok(()),
        Err(e) => {
            for samples in &mut block.output { samples.fill(0.0); }
            with_host(cx, |_, h| {
                if let Some(rec) = h.sub.audio.scripts.get(&node) { rec.io.submit(block); }
                Ok(())
            })?;
            return Err(e);
        }
    };
    let mark = cx.root_mark();
    cx.root(JsValue::from_obj(obj));
    cx.root(ev);
    cx.root(output);
    let result = dispatch(cx, JsValue::from_obj(obj), ev).map(|_| ());
    // What the handlers wrote plays even if one of them threw.
    with_host(cx, |vm, h| {
        let written = snapshot(vm, h, output);
        if let Some(rec) = h.sub.audio.scripts.get(&node) {
            for (c, samples) in block.output.iter_mut().enumerate() {
                match written.as_ref().and_then(|data| data.channel_data(c).ok()) {
                    Some(data) => samples.copy_from_slice(data),
                    None => samples.fill(0.0),
                }
            }
            rec.io.submit(block);
        }
        Ok(())
    })?;
    cx.root_reset(mark);
    result
}

/// `new AudioProcessingEvent(type, {playbackTime, inputBuffer, outputBuffer})`, all required.
fn event_ctor(cx: &mut JsContext, _: JsValue, a: &[JsValue]) -> JsResult<JsValue> {
    let init = arg(a, 1);
    if a.len() < 2 || !init.is_object() { return Err(cx.vm.type_error("AudioProcessingEvent needs a type and an AudioProcessingEventInit")); }
    let input = required_buffer(cx, init, "inputBuffer")?;
    let output = required_buffer(cx, init, "outputBuffer")?;
    let playback = cx.get_named(init, "playbackTime")?;
    if playback.is_undefined() { return Err(cx.vm.type_error("playbackTime is required")); }
    let playback = idl_num(cx, playback, false, "playbackTime")?;
    let event = construct_event(cx, a)?;
    let (vm, h) = host_parts(cx)?;
    let o = event.as_obj().ok_or_else(|| vm.type_error("Illegal invocation"))?;
    set_slot(vm, h, o, "playbackTime", JsValue::number(playback));
    set_slot(vm, h, o, "inputBuffer", input);
    set_slot(vm, h, o, "outputBuffer", output);
    Ok(event)
}

pub(super) fn install(vm: &mut Vm, h: &mut WebHost) {
    let event = define_interface(vm, h, "AudioProcessingEvent", "Event", event_ctor);
    slot_attributes!(vm, event, "playbackTime" "inputBuffer" "outputBuffer");
    let node = define_interface(vm, h, "ScriptProcessorNode", "AudioNode", illegal);
    slot_attributes!(vm, node, "bufferSize");
    event_handlers!(vm, node; "audioprocess");
}
