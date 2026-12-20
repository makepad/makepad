//! `ScriptProcessorNode`'s block exchange: the render side collects input a buffer at a time and
//! plays back what the host wrote for an earlier one.
//!
//! The block collected during period `n` reaches the host at its end and is played during period
//! `n + 2` (the node's double-buffered latency). Blocks are allocated up front and circulate over
//! two SPSC rings, so the render side never allocates or waits; a host that falls behind costs
//! silence.

use crate::{spsc_channel, SpscConsumer, SpscProducer, WorkletProcessorBridge};
use makepad_lock_free::UiCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Being filled, waiting to play, playing, and with the host.
const BLOCKS: usize = 6;

/// One buffer period: planar input for the host and the output it writes.
pub struct ScriptBlock {
    /// Context frame of the block's first input sample.
    pub start_frame: u64,
    pub input: Vec<Vec<f32>>,
    pub output: Vec<Vec<f32>>,
}

/// The host's end, used by one thread: blocks to process, and where to return them.
pub struct ScriptIo {
    filled: UiCell<SpscConsumer<Box<ScriptBlock>>>,
    processed: UiCell<SpscProducer<Box<ScriptBlock>>>,
}

impl ScriptIo {
    pub fn poll(&self) -> Option<Box<ScriptBlock>> {
        self.filled.with(|filled| filled.pop())
    }

    /// Return a polled block with its output written. A render side that is gone drops it.
    pub fn submit(&self, block: Box<ScriptBlock>) {
        let _ = self.processed.with(|processed| processed.push(block));
    }
}

struct ScriptBridge {
    size: usize,
    /// Frames of the current period already collected.
    position: usize,
    frame: u64,
    current: Option<Box<ScriptBlock>>,
    queued: Option<Box<ScriptBlock>>,
    playing: Option<Box<ScriptBlock>>,
    free: Vec<Box<ScriptBlock>>,
    filled: SpscProducer<Box<ScriptBlock>>,
    processed: SpscConsumer<Box<ScriptBlock>>,
    /// Raised when a block is handed over, so an offline render waits for its output.
    ready: Option<Arc<AtomicBool>>,
}

/// The render side of a node with `size`-frame buffers, to be driven as a worklet processor.
pub fn script_processor(
    size: usize,
    input_channels: usize,
    output_channels: usize,
    ready: Option<Arc<AtomicBool>>,
) -> (Box<dyn WorkletProcessorBridge>, ScriptIo) {
    let (filled, host_filled) = spsc_channel(BLOCKS);
    let (host_processed, processed) = spsc_channel(BLOCKS);
    let block = || {
        Box::new(ScriptBlock {
            start_frame: 0,
            input: vec![vec![0.0; size]; input_channels],
            output: vec![vec![0.0; size]; output_channels],
        })
    };
    let mut free = Vec::with_capacity(BLOCKS);
    free.extend((0..BLOCKS).map(|_| block()));
    let bridge = ScriptBridge {
        size,
        position: 0,
        frame: 0,
        current: None,
        queued: None,
        playing: None,
        free,
        filled,
        processed,
        ready,
    };
    (Box::new(bridge), ScriptIo { filled: UiCell::new(host_filled), processed: UiCell::new(host_processed) })
}

impl ScriptBridge {
    fn begin_period(&mut self, start_frame: u64) {
        self.free.extend(self.playing.take());
        self.playing = self.queued.take();
        while let Some(newer) = self.processed.pop() {
            self.free.extend(self.queued.replace(newer));
        }
        self.current = self.free.pop();
        if let Some(block) = self.current.as_mut() {
            block.start_frame = start_frame;
        }
    }
}

impl WorkletProcessorBridge for ScriptBridge {
    fn set_current_frame(&mut self, frame: u64) {
        self.frame = frame;
    }

    fn process(
        &mut self,
        inputs: &[&[&[f32]]],
        outputs: &mut [&mut [&mut [f32]]],
        _params: &[(&str, &[f32])],
    ) -> bool {
        let Some(out) = outputs.first_mut() else { return true };
        let frames = out.first().map_or(0, |channel| channel.len());
        let input = inputs.first().copied().unwrap_or(&[]);
        let mut at = 0;
        while at < frames {
            if self.position == 0 {
                self.begin_period(self.frame + at as u64);
            }
            let run = (frames - at).min(self.size - self.position);
            let (from, to) = (self.position, self.position + run);
            if let Some(block) = self.current.as_mut() {
                for (c, samples) in block.input.iter_mut().enumerate() {
                    match input.get(c) {
                        Some(channel) => samples[from..to].copy_from_slice(&channel[at..at + run]),
                        None => samples[from..to].fill(0.0),
                    }
                }
            }
            if let Some(block) = self.playing.as_ref() {
                for (channel, samples) in out.iter_mut().zip(&block.output) {
                    channel[at..at + run].copy_from_slice(&samples[from..to]);
                }
            }
            at += run;
            self.position = to;
            if self.position == self.size {
                self.position = 0;
                if let Some(block) = self.current.take() {
                    match self.filled.push(block) {
                        Ok(()) => {
                            if let Some(ready) = &self.ready {
                                ready.store(true, Ordering::Release);
                            }
                        }
                        Err(block) => self.free.push(block),
                    }
                }
            }
        }
        true
    }
}
