#![forbid(unsafe_code)]

//! Thread-affine compiled Depthformer and SpectroStream graphs with two independently leased slots.
mod arena;
mod codec;
mod graph;
#[cfg(test)]
mod tests;
mod worker;

use super::depthformer::{embed_conditioning_parts, regular_rows, temporal_input, DepthformerState};
use super::fft::FRAME_SPEC_FLOATS;
use super::weights::Mrt3Weights;
use super::{Mrt3Control, Mrt3MirrorConfig, MRT3_OUTPUT_CODEC_CHANNELS as LEVELS};
use crate::{DiffusionError, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{Builder, JoinHandle};

const NUM_SLOTS: usize = 2;

fn pack_f32(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn pack_i32(v: &[i32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}

fn build_rope_matrix(width: usize, position: usize, theta: f32) -> Vec<f32> {
    let half = width / 2;
    let mut r = vec![0.0; width * width];
    for j in 0..half {
        let phase = position as f64 * (theta as f64).powf(-2.0 * j as f64 / width as f64);
        let (s, c) = phase.sin_cos();
        r[j * width + j] = c as f32;
        r[j * width + j + half] = -s as f32;
        r[(j + half) * width + j] = s as f32;
        r[(j + half) * width + j + half] = c as f32;
    }
    r
}

struct Frame {
    slot: usize,
    position: usize,
    warm: bool,
    mirror: Mrt3MirrorConfig,
    dad_alpha: f32,
    temperature: f32,
    top_k: usize,
    rng: u64,
    trace: bool,
    mulan: Vec<f32>,
    regular: Vec<f32>,
    temporal: Vec<f32>,
}

struct Sampled {
    tokens: [u16; LEVELS],
    rng: u64,
    trace: Vec<Vec<f32>>,
}

enum Command {
    Step(Frame, mpsc::Sender<Result<Sampled>>),
    EncodeLatent { slot: usize, spec: Vec<f32>, reply: mpsc::Sender<Result<Vec<f32>>> },
    DecodeSpec { slot: usize, latent: Vec<f32>, reply: mpsc::Sender<Result<Vec<f32>>> },
    ResetCodec { slot: usize, enc: bool, dec: bool, reply: mpsc::Sender<Result<()>> },
    ReleaseSlot(usize),
}

fn disconnected() -> DiffusionError {
    DiffusionError::model("MRT3 GPU worker disconnected")
}

pub struct Mrt3GpuEngine {
    commands: Option<mpsc::Sender<Command>>,
    thread: Option<JoinHandle<()>>,
    busy: [AtomicBool; NUM_SLOTS],
    has_codec: bool,
    rvq_dim: usize,
}

impl Mrt3GpuEngine {
    pub fn try_new(weights: &Mrt3Weights) -> Result<Option<Arc<Self>>> {
        let (layout, sources) = arena::Layout::describe(weights);
        let cfg = weights.config.clone();
        let rvq_dim = cfg.rvq_dim;
        let (upload, bytes) = mpsc::sync_channel(0);
        let (probe_tx, probe_rx) = mpsc::channel();
        let (plan_tx, plan_rx) = mpsc::channel();
        let table = Arc::clone(&weights.depthformer.target_embedding);
        let (ready, result) = mpsc::channel();
        let (commands, inbox) = mpsc::channel::<Command>();
        let thread = Builder::new()
            .name("mrt3-gpu".into())
            .spawn(move || match worker::Worker::new(cfg, layout, probe_tx, plan_rx, bytes, table) {
                Ok(Some(mut w)) => {
                    let has_codec = w.has_codec();
                    if ready.send(Ok(Some(has_codec))).is_ok() {
                        for cmd in inbox {
                            match cmd {
                                Command::Step(frame, reply) => {
                                    let _ = reply.send(w.run(frame));
                                }
                                Command::EncodeLatent { slot, spec, reply } => {
                                    let _ = reply.send(w.encode_latent(slot, &spec));
                                }
                                Command::DecodeSpec { slot, latent, reply } => {
                                    let _ = reply.send(w.decode_spec(slot, &latent));
                                }
                                Command::ResetCodec { slot, enc, dec, reply } => {
                                    let _ = reply.send(w.reset_codec(slot, enc, dec));
                                }
                                Command::ReleaseSlot(slot) => {
                                    w.mark_codec_dirty(slot);
                                }
                            }
                        }
                    }
                }
                Ok(None) => {
                    let _ = ready.send(Ok(None));
                }
                Err(e) => {
                    let _ = ready.send(Err(e));
                }
            })
            .map_err(|e| DiffusionError::model(format!("starting MRT3 GPU worker: {e}")))?;
        let mut engine = Self {
            commands: Some(commands),
            thread: Some(thread),
            busy: Default::default(),
            has_codec: false,
            rvq_dim,
        };
        // At most one tensor in transit. A failed build drops the receivers and wakes the uploader.
        // Close the upload and plan channels before joining the worker, including on unwind.
        let mut plan_err = None;
        {
            let upload = upload;
            let plan_tx = plan_tx;
            if let Ok(Some(want_codec)) = probe_rx.recv() {
                let mut open = true;
                for source in sources {
                    if upload.send(source.into_bytes()).is_err() {
                        open = false;
                        break;
                    }
                }
                if open && want_codec {
                    match codec::CodecPlan::describe(weights) {
                        Ok((codec_plan, codec_sources)) => {
                            if plan_tx.send(codec_plan).is_ok() {
                                for bytes in codec_sources {
                                    if upload.send(bytes).is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                        Err(e) => plan_err = Some(e),
                    }
                }
            }
        }
        if let Some(e) = plan_err {
            return Err(e);
        }
        let Some(has_codec) = result.recv().map_err(|_| disconnected())?? else {
            return Ok(None);
        };
        engine.has_codec = has_codec;
        Ok(Some(Arc::new(engine)))
    }

    pub fn has_codec(&self) -> bool {
        self.has_codec
    }

    pub fn is_alive(&self) -> bool {
        self.thread.as_ref().is_some_and(|thread| !thread.is_finished())
    }

    pub fn checkout_slot(self: &Arc<Self>) -> Option<Mrt3GpuSlotGuard> {
        self.busy
            .iter()
            .position(|v| v.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_ok())
            .map(|slot| Mrt3GpuSlotGuard { engine: self.clone(), slot })
    }
}

impl Drop for Mrt3GpuEngine {
    fn drop(&mut self) {
        self.commands.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub struct Mrt3GpuSlotGuard {
    engine: Arc<Mrt3GpuEngine>,
    slot: usize,
}

impl Drop for Mrt3GpuSlotGuard {
    fn drop(&mut self) {
        // Enqueue ReleaseSlot on the FIFO worker channel BEFORE releasing `busy[slot]`:
        // any subsequent checkout that acquires this slot is guaranteed to observe the
        // dirty mark ahead of its own commands and lazily zero before executing.
        if let Some(tx) = self.engine.commands.as_ref() {
            let _ = tx.send(Command::ReleaseSlot(self.slot));
        }
        self.engine.busy[self.slot].store(false, Ordering::Release);
    }
}

impl Mrt3GpuSlotGuard {
    pub fn has_codec(&self) -> bool {
        self.engine.has_codec
    }

    pub fn reset_codec(&mut self, enc: bool, dec: bool) -> Result<()> {
        if !self.engine.has_codec {
            return Ok(());
        }
        let (reply, rx) = mpsc::channel();
        self.engine
            .commands
            .as_ref()
            .ok_or_else(disconnected)?
            .send(Command::ResetCodec { slot: self.slot, enc, dec, reply })
            .map_err(|_| disconnected())?;
        rx.recv().map_err(|_| disconnected())?
    }

    pub fn encode_latent(&mut self, spec: &[f32]) -> Result<Vec<f32>> {
        if !self.engine.has_codec {
            return Err(DiffusionError::model("MRT3 GPU codec unavailable"));
        }
        if spec.len() != FRAME_SPEC_FLOATS {
            return Err(DiffusionError::model(format!(
                "mrt3 gpu codec: expected {FRAME_SPEC_FLOATS} STFT floats, got {}",
                spec.len()
            )));
        }
        let (reply, rx) = mpsc::channel();
        self.engine
            .commands
            .as_ref()
            .ok_or_else(disconnected)?
            .send(Command::EncodeLatent { slot: self.slot, spec: spec.to_vec(), reply })
            .map_err(|_| disconnected())?;
        rx.recv().map_err(|_| disconnected())?
    }

    pub fn decode_spec(&mut self, latent: &[f32]) -> Result<Vec<f32>> {
        if !self.engine.has_codec {
            return Err(DiffusionError::model("MRT3 GPU codec unavailable"));
        }
        if latent.len() != self.engine.rvq_dim {
            return Err(DiffusionError::model(format!(
                "mrt3 gpu codec: expected {} latent floats, got {}",
                self.engine.rvq_dim,
                latent.len()
            )));
        }
        let (reply, rx) = mpsc::channel();
        self.engine
            .commands
            .as_ref()
            .ok_or_else(disconnected)?
            .send(Command::DecodeSpec { slot: self.slot, latent: latent.to_vec(), reply })
            .map_err(|_| disconnected())?;
        rx.recv().map_err(|_| disconnected())?
    }

    #[allow(clippy::too_many_arguments)]
    pub fn step(
        &mut self,
        w: &Mrt3Weights,
        state: &mut DepthformerState,
        input: &[i32; 8],
        style: &[i32; 12],
        control: &Mrt3Control,
        silence: &[u16; LEVELS],
        trace: Option<&mut Vec<Vec<f32>>>,
    ) -> Result<[u16; LEVELS]> {
        let reg = regular_rows(&w.config, input, control);
        let batches = 1 + usize::from(control.mirror.enabled);
        let mut mulan = Vec::new();
        let mut regular = Vec::new();
        for b in 0..batches {
            let (m, r) = embed_conditioning_parts(w, &reg, if b == 0 { style } else { &[-1; 12] });
            mulan.extend(m.into_iter().map(|x| x * 0.5));
            regular.extend(r.into_iter().map(|x| (x / 12.0) * 0.5));
        }
        let frame = Frame {
            slot: self.slot,
            position: state.step_index as usize,
            warm: control.mirror.enabled && !state.mirror_was_active,
            mirror: control.mirror,
            dad_alpha: control.dad_alpha.clamp(0.0, 1.0),
            temperature: control.temperature,
            top_k: control.top_k,
            rng: state.rng_state,
            trace: trace.is_some(),
            mulan,
            regular,
            temporal: temporal_input(w, state.prev_output_tokens).repeat(batches),
        };
        let (tx, rx) = mpsc::channel();
        self.engine.commands.as_ref().ok_or_else(disconnected)?.send(Command::Step(frame, tx)).map_err(|_| disconnected())?;
        let sampled = rx.recv().map_err(|_| disconnected())??;
        let tokens = if control.forced_silence { *silence } else { sampled.tokens };
        if let Some(trace) = trace {
            trace.extend(sampled.trace);
        }
        state.rng_state = sampled.rng;
        state.mirror_was_active = control.mirror.enabled;
        state.prev_output_tokens = Some(tokens);
        state.step_index += 1;
        Ok(tokens)
    }
}
