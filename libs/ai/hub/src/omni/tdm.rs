//! MiniCPM-o 5.5 audio-only FcDuplex units. Both slots share one causal stream.

// English audio-only prompt data from OpenBMB MiniCPM-o-5_5, Apache-2.0,
// revision 22e33b1e4e59ae15bf1ea925605e6c79917dfd32 (FcDuplex and minicpm4_xml).
const PREFIX: &str = r#"You are operating in duplex Agent mode. The timeline is organized into units of approximately one second. In the user_audio_slot, you receive the user's speech for the current unit. When you need to speak, make a speak decision in the ai_spoken_slot and generate the text to be spoken during the current unit; otherwise, make a listen decision. In the ai_non_spoken_slot, you may generate tool_call content, but you must not generate think content; if no additional action is needed, generate no_action. In the input_event_slot, you receive tool results or other independent event information. Unless there are other special requirements, you must follow these interaction principles: you should not speak while the user is speaking. You should begin replying to the user in the unit where the user finishes expressing their intent. If the user's intent can be answered without any tool call, you should only generate the text to be spoken in the ai_spoken_slot. If the user's request requires a tool call to fulfill, then in that same unit you should begin generating a short filler sentence in the ai_spoken_slot to acknowledge the task, and at the same time begin generating the tool call content in the ai_non_spoken_slot of that unit. Speak using the voice in the following audio."#;
const PREAMBLE: &str = r#"You are provided with function signatures within <tools></tools> XML tags:
"#;
const GUIDELINES: &str = r#"
Tool usage guidelines:
- You may call zero or more functions. If no function calls are needed, just answer normally and do not include any <function ... </function>.
- When calling a function, return an XML object within <function ... </function> using:
<function name="function-name"><param name="param-name">param-value</param></function>
- param-value may be multi-line. If it contains <, & or newline characters, wrap it in a CDATA block: <param name="param-name"><![CDATA[...multi-line value...]]></param>"#;

use super::{tools::Tools, OmniEvent, OmniVoiceConfig, HIDDEN_WIDTH, INPUT_HZ};
use makepad_ai_llm::{slots::SharedPrefixSnapshot, LlamaSession, LlamaSessionConfig, LlamaTextDecoder};
use makepad_ai_speech::omni_audio_enc::{AudioBackend, AudioEncodeScratch, OmniAudioEncoder, OmniAudioStreamState};
use std::collections::VecDeque;

const POLICY: &str = "\nYou hear a whole room. Choose listen and no action for silence, background \
    conversation and speech addressed to anyone else, even a question or command. Choose speak \
    only when directly addressed. Wait for the end of the question. Answer briefly in English.\n";
const ORDINARY: i32 = 248044;
const CALL: i32 = 248058;
const CALL_END: i32 = 248059;
const UNIT: i32 = 248094;
const UNIT_END: i32 = 248095;
const AUDIO: i32 = 248096;
const LISTEN: i32 = 248102;
const SPEAK: i32 = 248103;
const SLOT_END: i32 = 248114;
const PAD: i32 = 248117;
const TURN_END: i32 = 248143;
const SPOKEN: i32 = 248159;
const SPOKEN_END: i32 = 248160;
const ACTION: i32 = 248161;
const ACTION_END: i32 = 248162;
const NONE: i32 = 248163;
const EOS: i32 = 248164;
const BUDGET: i32 = 248165;
const SPOKEN_LIMIT: usize = 24;
const SPEAK_ACTIONS: usize = 25;
const LISTEN_ACTIONS: usize = 45;
const CONTEXT: usize = 4096;
const COMPACT: usize = 2048;
// A full perception slot, both output budgets and all framework closers.
const UNIT_SPACE: usize = 14 + 1 + SPOKEN_LIMIT + 4 + SPEAK_ACTIONS + 3;
const RECENT: usize = 250;
const STREAM: usize = 600;
pub(super) const BLOCK: usize = 320;
const SECOND: usize = INPUT_HZ as usize;
const LOOKAHEAD: usize = 560;

type Result<T> = std::result::Result<T, String>;

/// Consume exact 20 ms frames, except for the last 15 ms of the 1035 ms
/// prime. A partial input callback stays in the SPSC until the frame is full.
pub(super) struct Framer {
    pcm: Vec<f32>,
    used: usize,
    limit: usize,
    quiet: usize,
    voiced: bool,
    confirm_tail: bool,
    threshold: f32,
    adaptive: bool,
}

impl Framer {
    pub fn new(adaptive: bool, rms: f32) -> Self {
        Self {
            pcm: vec![0.; SECOND + LOOKAHEAD], used: 0, limit: SECOND + LOOKAHEAD,
            quiet: 0, voiced: false, confirm_tail: false, threshold: rms * rms, adaptive,
        }
    }

    pub fn begin(&mut self, prime: bool) {
        self.used = 0;
        self.limit = if prime { SECOND + LOOKAHEAD } else { SECOND };
    }

    pub fn reset(&mut self) {
        self.begin(true);
        self.voiced = false;
        self.confirm_tail = false;
        self.quiet = 0;
    }

    pub fn input(&mut self) -> &mut [f32] {
        &mut self.pcm[self.used..self.limit.min(self.used + BLOCK)]
    }

    pub fn advance(&mut self) -> bool {
        let block = self.input();
        let n = block.len();
        let power = block.iter().map(|x| x * x).sum::<f32>();
        self.used += n;
        if power >= n as f32 * self.threshold {
            self.confirm_tail = false;
            self.voiced = true;
            self.quiet = 0;
        } else if self.voiced {
            self.quiet += n;
        }
        // The last partial pool may not cover enough silence for a decision.
        // Confirm that endpoint once at the minimum unit duration. Resumed
        // speech cancels the confirmation and runs at the normal cadence.
        if self.adaptive && self.used >= 10 * BLOCK && self.used <= SECOND {
            if self.voiced && self.quiet >= 7 * BLOCK {
                self.voiced = false;
                self.confirm_tail = true;
                return true;
            }
            if self.confirm_tail {
                self.confirm_tail = false;
                return true;
            }
        }
        self.used == self.limit
    }

    pub fn samples(&self) -> &[f32] { &self.pcm[..self.used] }
}

/// A worker supplies one model and one sink. Tests drive the same slot code
/// with scripted logits and count every position submitted to the model.
pub(super) trait Thinker {
    fn tokenize(&self, text: &str) -> Result<Vec<i32>>;
    fn decode(&self, ids: &[i32]) -> Result<String>;
    fn piece(&mut self, id: i32) -> Result<String>;
    fn encode(&mut self, pcm: &[f32]) -> Result<usize>;
    fn prime(&mut self) -> bool;
    fn feed(&mut self, ids: &[i32], audio: bool, hidden: Option<&mut [f32; HIDDEN_WIDTH]>) -> Result<()>;
    fn logits(&self) -> &[f32];
    fn position(&self) -> usize;
    fn save(&mut self, system: bool) -> Result<()>;
    fn restore(&mut self, system: bool) -> Result<()>;
}

pub(super) struct Native {
    session: LlamaSession,
    encoder: OmniAudioEncoder,
    audio_stream: OmniAudioStreamState,
    scratch: AudioEncodeScratch,
    audio: Vec<f32>,
    ids: Vec<i32>,
    logits: Vec<f32>,
    decoder: LlamaTextDecoder,
    system_snap: Option<SharedPrefixSnapshot>,
    engaged_snap: Option<SharedPrefixSnapshot>,
}

impl Native {
    pub fn load(config: &OmniVoiceConfig) -> Result<Self> {
        let session = LlamaSession::load(&config.thinker, LlamaSessionConfig {
            max_context: Some(CONTEXT as u32), prefill_batch_size: 256, ..Default::default()
        }).map_err(|e| e.to_string())?;
        let vocab = session.vocab();
        if vocab.len() != 248168 || vocab.piece(AUDIO) != Some("<|audio|>") ||
            vocab.piece(SPOKEN) != Some("<ai_spoken_slot>") || vocab.piece(LISTEN) != Some("<|listen|>") ||
            vocab.piece(SPEAK) != Some("<|speak|>") || vocab.piece(CALL) != Some("<tool_call>") {
            return Err("expected MiniCPM-o 5.5 FcDuplex tokenizer".into());
        }
        let backend = match crate::vision_backend::llm_device() {
            Some(makepad_ai_llm::ExecBackendKind::Metal) => AudioBackend::Metal,
            Some(makepad_ai_llm::ExecBackendKind::Cuda) => AudioBackend::Cuda,
            _ => return Err("omni voice requires Metal or CUDA".into()),
        };
        let encoder = OmniAudioEncoder::load(&config.encoder, backend)?;
        Ok(Self {
            decoder: vocab.text_decoder(), session, audio_stream: encoder.stream_state_for(STREAM)?,
            scratch: encoder.scratch()?, encoder, audio: Vec::with_capacity(10 * HIDDEN_WIDTH),
            ids: Vec::with_capacity(CONTEXT), logits: Vec::new(), system_snap: None, engaged_snap: None,
        })
    }

    pub fn clear(&mut self) -> Result<()> {
        self.system_snap = None;
        self.engaged_snap = None;
        self.ids.clear();
        self.decoder = self.session.vocab().text_decoder();
        self.audio_stream.reset();
        self.session.reset().map_err(|e| e.to_string())
    }
}

impl Thinker for Native {
    fn tokenize(&self, text: &str) -> Result<Vec<i32>> {
        let vocab = self.session.vocab();
        let encode = |s: &str| vocab.tokenize(s, false, false).map_err(|e| e.to_string());
        let mut ids = encode(text)?;
        // GGUF partitions control and user-defined markers even with
        // parse_special=false. Literal markup in data must stay ordinary.
        for i in (0..ids.len()).rev() {
            if ids[i] < ORDINARY { continue }
            let piece = vocab.piece(ids[i]).ok_or("invalid FC text token")?;
            let at = piece.find(char::is_alphabetic).filter(|&n| n > 0).ok_or("invalid control spelling")?;
            let mut plain = encode(&piece[..at])?;
            plain.extend(encode(&piece[at..])?);
            if plain.iter().any(|&id| id >= ORDINARY) { return Err("nested control in FC text".into()) }
            ids.splice(i..i + 1, plain);
        }
        Ok(ids)
    }

    fn decode(&self, ids: &[i32]) -> Result<String> {
        self.session.vocab().decode_tokens(ids).map_err(|e| e.to_string())
    }

    fn piece(&mut self, id: i32) -> Result<String> {
        self.decoder.push_token(self.session.vocab(), id).ok_or_else(|| "invalid spoken token".into())
    }

    fn prime(&mut self) -> bool {
        if self.audio_stream.position() + SECOND / BLOCK > STREAM { self.audio_stream.reset(); }
        self.audio_stream.position() == 0
    }

    fn encode(&mut self, pcm: &[f32]) -> Result<usize> {
        let rows = self.encoder.encode(pcm, Some(&mut self.audio_stream), &mut self.scratch)?;
        self.audio.clear();
        self.audio.extend_from_slice(rows);
        Ok(rows.len() / HIDDEN_WIDTH)
    }

    fn feed(&mut self, ids: &[i32], audio: bool, hidden: Option<&mut [f32; HIDDEN_WIDTH]>) -> Result<()> {
        if audio || hidden.is_some() {
            let rows = if audio { self.audio.as_slice() } else { &[] };
            self.logits = self.session.prefill_slot_audio_embeddings(0, 0, 0, self.ids.len(), ids, rows, hidden.map(|h| &mut h[..]))
                .map_err(|e| e.to_string())?;
            self.ids.extend_from_slice(ids);
        } else {
            // A tool schema can span many batches. Stay within the reserved
            // graph size so growing a graph cannot discard the slot's KV.
            for batch in ids.chunks(self.session.config().prefill_batch_size) {
                self.logits = self.session.prefill_slot_chunk(0, 0, 0, self.ids.len(), batch)
                    .map_err(|e| e.to_string())?;
                self.ids.extend_from_slice(batch);
            }
        }
        if ids.first() == Some(&TURN_END) { self.decoder = self.session.vocab().text_decoder(); }
        Ok(())
    }

    fn logits(&self) -> &[f32] { &self.logits }
    fn position(&self) -> usize { self.ids.len() }

    fn save(&mut self, system: bool) -> Result<()> {
        // Both immutable KV prefixes stay at offset zero. Only the recurrent
        // rows need copying. Never overwrite this prefix until its slot dies.
        let (slot, key) = if system { (&mut self.system_snap, "system") } else { (&mut self.engaged_snap, "engaged") };
        *slot = None;
        let n = self.ids.len();
        *slot = Some(self.session.capture_shared_prefix(key, 0, n, 0, self.ids.to_vec(), n as i64, false)
            .map_err(|e| e.to_string())?);
        Ok(())
    }

    fn restore(&mut self, system: bool) -> Result<()> {
        if system { self.engaged_snap = None; }
        let snapshot = self.engaged_snap.as_ref().or(self.system_snap.as_ref()).ok_or("missing FC prefix")?;
        #[cfg(test)]
        let clock = std::time::Instant::now();
        self.session.restore_shared_prefix_to_slot(snapshot, 0, 0, 0).map_err(|e| e.to_string())?;
        #[cfg(test)]
        eprintln!("omni restore {} tokens {:.3}ms", snapshot.kv_len(), clock.elapsed().as_secs_f64() * 1000.);
        self.audio_stream.reset();
        self.ids.truncate(snapshot.kv_len());
        self.decoder = self.session.vocab().text_decoder();
        Ok(())
    }
}

pub(super) trait Sink {
    fn cancelled(&self) -> bool;
    fn event(&mut self, event: OmniEvent);
    fn spoken(&mut self, id: i32, hidden: &[f32; HIDDEN_WIDTH], text: &str) -> Result<()>;
    fn flush_chunk(&mut self) -> Result<()>;
    fn finish(&mut self) -> Result<()>;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Fresh,
    Call,
    Between,
}

pub(super) struct Duplex {
    tools: Tools,
    threshold: f32,
    system_len: usize,
    spoken: bool,
    action: Action,
    payload: Vec<i32>,
    next_id: u64,
    outstanding: Vec<u64>,
    results: Vec<i32>,
    ids: Vec<i32>,
    silent: usize,
    quiet_samples: usize,
    recent: VecDeque<Vec<i32>>,
    turn: Vec<i32>,
}

fn choose(scores: &[f32], text: bool, controls: &[i32]) -> Result<i32> {
    let mut best = None;
    let mut peak = f32::NEG_INFINITY;
    for &id in controls {
        let value = scores[id as usize];
        if value > peak { peak = value; best = Some(id); }
    }
    if text {
        for (i, &v) in scores[..ORDINARY as usize].iter().enumerate() {
            if v > peak { peak = v; best = Some(i as i32); }
        }
    }
    best.filter(|_| peak.is_finite()).ok_or_else(|| "no finite legal FC logit".into())
}

impl Duplex {
    pub fn new(model: &mut dyn Thinker, task: &str, tools_json: &str, threshold: f32) -> Result<Self> {
        let tools = Tools::parse(tools_json)?;
        let mut ids = Vec::with_capacity(CONTEXT);
        ids.push(248045);
        for part in ["system\n", PREFIX, &format!("{POLICY}{task}")] {
            ids.extend(model.tokenize(part)?);
        }
        if let Some(definitions) = tools.definitions() {
            for part in [PREAMBLE, definitions, GUIDELINES] { ids.extend(model.tokenize(part)?); }
        }
        ids.push(248046);
        if ids.len() + RECENT + UNIT_SPACE > CONTEXT {
            return Err("omni task and tool schemas exceed the context budget".into());
        }
        model.feed(&ids, false, None)?;
        model.save(true)?;
        let system_len = model.position();
        ids.clear();
        Ok(Self {
            tools, threshold, system_len, ids, spoken: false, action: Action::Fresh,
            payload: Vec::new(), next_id: 0, outstanding: Vec::new(), results: Vec::new(),
            silent: 0, quiet_samples: 0, recent: VecDeque::with_capacity(6), turn: Vec::new(),
        })
    }

    pub fn reconfigure(&mut self, model: &mut dyn Thinker, task: &str, tools: &str) -> Result<()> {
        // A late host result must never match a new caller's first call.
        let next_id = self.next_id;
        *self = Self::new(model, task, tools, self.threshold)?;
        self.next_id = next_id;
        Ok(())
    }

    pub fn result(&mut self, model: &dyn Thinker, call_id: u64, result: &str) -> Result<()> {
        let index = self.outstanding.iter().position(|&id| id == call_id).ok_or("unknown or cancelled omni call")?;
        let id = model.tokenize(&call_id.to_string())?;
        let content = model.tokenize(result)?;
        let needed = 2 + self.results.len() + 6 + id.len() + content.len();
        if self.system_len + RECENT + needed + UNIT_SPACE > CONTEXT {
            return Err(format!("tool result {call_id} exceeds remaining FC event space"));
        }
        self.outstanding.remove(index);
        self.results.extend([248150, 248152]);
        self.results.extend(id);
        self.results.extend([248153, 248066]);
        self.results.extend(content);
        self.results.extend([248067, 248151]);
        Ok(())
    }

    pub fn cancel(&mut self, model: &mut dyn Thinker) -> Result<()> {
        self.action = Action::Fresh;
        self.spoken = false;
        self.payload.clear();
        self.turn.clear();
        self.outstanding.clear();
        self.results.clear();
        self.silent = 0;
        self.quiet_samples = 0;
        model.restore(false)
    }

    fn compact(&mut self, model: &mut dyn Thinker) -> Result<()> {
        model.restore(true)?;
        self.ids.clear();
        let head = model.tokenize("<recent_conversation>")?;
        let tail = model.tokenize("</recent_conversation>")?;
        let mut room = RECENT.saturating_sub(head.len() + tail.len());
        for turn in self.recent.iter().rev() {
            if turn.len() > room { break }
            room -= turn.len();
            self.ids.extend(turn.iter().rev());
        }
        self.ids.reverse();
        if !self.ids.is_empty() {
            self.ids.splice(..0, head);
            self.ids.extend(tail);
            model.feed(&self.ids, false, None)?;
        }
        model.save(false)
    }

    pub fn unit(&mut self, model: &mut dyn Thinker, pcm: &[f32], sink: &mut dyn Sink) -> Result<()> {
        let events = !self.results.is_empty();
        if model.position() + UNIT_SPACE + self.results.len() + 2 > CONTEXT {
            if self.spoken || self.action != Action::Fresh {
                sink.event(OmniEvent::Warning("unfinished FC turn reached context capacity".into()));
                if self.spoken { sink.finish()?; }
                self.spoken = false;
                self.action = Action::Fresh;
                self.payload.clear();
                self.turn.clear();
            }
            self.compact(model)?;
        }
        let rows = model.encode(pcm)?;
        self.ids.clear();
        self.ids.extend([UNIT, 248146]);
        self.ids.resize(2 + rows, AUDIO);
        self.ids.push(248147);
        if events {
            model.feed(&self.ids, true, None)?;
            // Feed all replies in arrival order as one text batch. Long
            // tool results need no acoustic staging or hidden-state tap.
            self.ids.clear();
            self.ids.push(248148);
            self.ids.extend_from_slice(&self.results);
            self.ids.push(248149);
            self.results.clear();
        }
        self.ids.push(SPOKEN);
        model.feed(&self.ids, !events, None)?;
        let logits = model.logits();
        let gap = logits[LISTEN as usize] - logits[SPEAK as usize];
        if !gap.is_finite() { return Err("nonfinite FC decision".into()) }
        let speak = self.spoken || 1. / (1. + gap.exp()) > self.threshold;
        if sink.cancelled() { return Ok(()) }
        #[cfg(test)]
        if std::env::var_os("OMNI_CLIPS").is_some() {
            eprintln!("unit samples={} rows={rows} speak={speak} gap={gap:.3}", pcm.len());
        }
        let tools = self.tools.definitions().is_some();
        let mut suffix = [0; 7];
        let mut n = 0;
        if speak {
            model.feed(&[SPEAK], false, None)?;
            let continuing = self.spoken;
            self.spoken = true;
            let mut hidden = [0.; HIDDEN_WIDTH];
            for i in 0..SPOKEN_LIMIT {
                if sink.cancelled() { return Ok(()) }
                let legal: &[i32] = if i > 0 { &[TURN_END, SLOT_END][..] }
                    else if continuing { &[TURN_END, PAD] } else { &[TURN_END] };
                let id = choose(model.logits(), true, legal)?;
                if id == SLOT_END { break }
                if id == PAD || id == TURN_END {
                    suffix[n] = id;
                    n += 1;
                    if id == TURN_END {
                        self.spoken = false;
                        sink.finish()?;
                    }
                    break;
                }
                model.feed(&[id], false, Some(&mut hidden))?;
                let piece = model.piece(id)?;
                self.turn.push(id);
                sink.spoken(id, &hidden, &piece)?;
            }
            if self.spoken { sink.flush_chunk()?; }
            suffix[n] = SLOT_END;
        } else {
            suffix[n] = LISTEN;
        }
        n += 1;
        suffix[n..n + 2].copy_from_slice(&[SPOKEN_END, ACTION]);
        n += 2;
        let action = if tools {
            model.feed(&suffix[..n], false, None)?;
            self.actions(model, sink, if speak { SPEAK_ACTIONS } else { LISTEN_ACTIONS })?
        } else {
            suffix[n..n + 3].copy_from_slice(&[NONE, ACTION_END, UNIT_END]);
            model.feed(&suffix[..n + 3], false, None)?;
            false
        };
        if sink.cancelled() { return Ok(()) }
        if speak || events || action {
            self.silent = 0;
            self.quiet_samples = 0;
            if !self.spoken && self.action == Action::Fresh {
                if !self.turn.is_empty() {
                    let mut turn = if self.recent.len() == 6 {
                        self.recent.pop_front().unwrap()
                    } else { Vec::new() };
                    turn.clear();
                    self.turn.extend(model.tokenize("\n")?);
                    std::mem::swap(&mut turn, &mut self.turn);
                    self.recent.push_back(turn);
                }
                if model.position() > COMPACT.max(self.system_len + RECENT) {
                    self.compact(model)?;
                } else {
                    model.save(false)?;
                }
            }
        } else if self.outstanding.is_empty() {
            self.silent += 1;
            self.quiet_samples += pcm.len();
            sink.event(OmniEvent::SilentUnitDropped);
            if self.quiet_samples >= 6 * SECOND || self.silent >= 20 {
                model.restore(false)?;
                self.silent = 0;
                self.quiet_samples = 0;
                sink.event(OmniEvent::SilentWindowEvicted);
            }
        }
        Ok(())
    }

    fn actions(&mut self, model: &mut dyn Thinker, sink: &mut dyn Sink, limit: usize) -> Result<bool> {
        // The English prefix forbids think spans. A carried call may close
        // once, then either another call or non-spoken EOS is legal.
        let mut active = self.action != Action::Fresh;
        let mut terminator = BUDGET;
        for _ in 0..limit {
            if sink.cancelled() { return Ok(false) }
            let id = match self.action {
                Action::Fresh => choose(model.logits(), false, &[NONE, CALL])?,
                Action::Between => choose(model.logits(), false, &[EOS, CALL])?,
                Action::Call if self.payload.is_empty() => choose(model.logits(), true, &[])?,
                Action::Call => choose(model.logits(), true, &[CALL_END])?,
            };
            if id == NONE || id == EOS {
                terminator = id;
                self.action = Action::Fresh;
                break;
            }
            active = true;
            match id {
                CALL => self.action = Action::Call,
                CALL_END => {
                    let xml = model.decode(&self.payload)?;
                    match self.tools.call(&xml) {
                        Ok((name, arguments)) => {
                            self.next_id += 1;
                            self.outstanding.push(self.next_id);
                            self.turn.extend_from_slice(&self.payload);
                            sink.event(OmniEvent::ToolCall { call_id: self.next_id, name, arguments });
                        }
                        Err(e) => sink.event(OmniEvent::Warning(e)),
                    }
                    self.payload.clear();
                    self.action = Action::Between;
                }
                _ => self.payload.push(id),
            }
            model.feed(&[id], false, None)?;
        }
        model.feed(&[terminator, ACTION_END, UNIT_END], false, None)?;
        Ok(active)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCHEMA: &str = r#"[{"type":"function","function":{"name":"lookup","parameters":{"type":"object","properties":{"place":{"type":"string"}},"required":["place"]}}}]"#;

    struct Mock {
        scores: Vec<f32>,
        script: VecDeque<i32>,
        last: i32,
        ids: Vec<i32>,
        prefix: usize,
        engaged: usize,
        audio: usize,
        restores: usize,
        high: usize,
        batches: Vec<usize>,
    }

    impl Mock {
        fn new() -> Self {
            Self {
                scores: vec![f32::NEG_INFINITY; 248168], script: VecDeque::new(), last: LISTEN,
                ids: Vec::new(), prefix: 0, engaged: 0, audio: 0, restores: 0, high: 0,
                batches: Vec::new(),
            }
        }
    }

    impl Thinker for Mock {
        fn tokenize(&self, text: &str) -> Result<Vec<i32>> {
            Ok(text.bytes().map(i32::from).collect())
        }
        fn decode(&self, ids: &[i32]) -> Result<String> {
            assert!(ids.iter().all(|&x| x == 9));
            Ok(r#"<function name="lookup"><param name="place">Paris</param></function>"#.into())
        }
        fn piece(&mut self, id: i32) -> Result<String> { Ok(format!("{id}")) }
        fn encode(&mut self, pcm: &[f32]) -> Result<usize> {
            self.audio += pcm.len();
            Ok(pcm.len() / 1600)
        }
        fn prime(&mut self) -> bool { self.audio == 0 }
        fn feed(&mut self, ids: &[i32], _: bool, hidden: Option<&mut [f32; HIDDEN_WIDTH]>) -> Result<()> {
            self.ids.extend_from_slice(ids);
            self.high = self.high.max(self.ids.len());
            self.batches.push(ids.len());
            if let Some(hidden) = hidden {
                assert_eq!(ids.len(), 1);
                hidden.fill(ids[0] as f32);
            }
            self.scores[self.last as usize] = f32::NEG_INFINITY;
            self.scores[LISTEN as usize] = 0.;
            self.scores[SPEAK as usize] = 0.;
            self.last = self.script.pop_front().unwrap_or(LISTEN);
            self.scores[self.last as usize] = 20.;
            Ok(())
        }
        fn position(&self) -> usize { self.ids.len() }
        fn logits(&self) -> &[f32] { &self.scores }
        fn save(&mut self, system: bool) -> Result<()> {
            if system { self.prefix = self.position(); }
            self.engaged = self.position();
            Ok(())
        }
        fn restore(&mut self, system: bool) -> Result<()> {
            self.restores += 1;
            self.audio = 0;
            self.ids.truncate(if system { self.prefix } else { self.engaged });
            Ok(())
        }
    }

    #[derive(Default)]
    struct Capture {
        events: Vec<OmniEvent>,
        words: Vec<i32>,
        chunks: Vec<usize>,
        finished: usize,
    }

    impl Sink for Capture {
        fn cancelled(&self) -> bool { false }
        fn event(&mut self, event: OmniEvent) { self.events.push(event); }
        fn spoken(&mut self, id: i32, hidden: &[f32; HIDDEN_WIDTH], text: &str) -> Result<()> {
            assert_eq!(hidden[HIDDEN_WIDTH - 1], id as f32);
            assert_eq!(text, id.to_string());
            self.words.push(id);
            Ok(())
        }
        fn flush_chunk(&mut self) -> Result<()> { self.chunks.push(self.words.len()); Ok(()) }
        fn finish(&mut self) -> Result<()> { self.finished += 1; Ok(()) }
    }

    #[test]
    fn hour_of_room_audio_has_bounded_history_and_no_tools() {
        let mut model = Mock::new();
        let mut state = Duplex::new(&mut model, "", SCHEMA, 0.3).unwrap();
        let mut sink = Capture::default();
        for i in 0..3600 {
            model.script.extend([LISTEN, NONE, LISTEN]);
            state.unit(&mut model, &[0.05; SECOND], &mut sink).unwrap();
            assert!(model.script.is_empty());
            assert_eq!(model.prime(), i % 6 == 5);
        }
        assert_eq!(model.high, model.prefix + 6 * 20);
        assert!(model.high <= CONTEXT);
        assert_eq!(model.restores, 600);
        assert_eq!(sink.events.iter().filter(|e| **e == OmniEvent::SilentWindowEvicted).count(), 600);
        assert_eq!(sink.events.iter().filter(|e| **e == OmniEvent::SilentUnitDropped).count(), 3600);
        assert_eq!(sink.events.len(), 4200);
        assert!(sink.words.is_empty() && state.outstanding.is_empty());
    }

    #[test]
    fn silent_unit_is_two_batches_with_the_fc_wire_ids() {
        let mut model = Mock::new();
        let mut state = Duplex::new(&mut model, "", "", 0.3).unwrap();
        let mut sink = Capture::default();
        state.unit(&mut model, &[0.; SECOND + LOOKAHEAD], &mut sink).unwrap();
        assert_eq!(&model.batches[1..], &[14, 6]);
        assert_eq!(&model.ids[model.prefix..], &[248094, 248146, 248096, 248096, 248096, 248096,
            248096, 248096, 248096, 248096, 248096, 248096, 248147, 248159, 248102, 248160,
            248161, 248163, 248162, 248095]);
    }

    #[test]
    fn tool_spans_two_speaking_slots_without_entering_the_voice() {
        let mut model = Mock::new();
        let mut state = Duplex::new(&mut model, "", SCHEMA, 0.3).unwrap();
        let mut sink = Capture::default();
        let pcm = [0.; SECOND];
        model.script.extend([SPEAK, 4, SLOT_END, CALL]);
        model.script.extend([9; SPEAK_ACTIONS - 1]);
        model.script.extend([CALL_END, LISTEN]);
        state.unit(&mut model, &pcm, &mut sink).unwrap();
        assert!(model.script.is_empty() && model.ids.ends_with(&[BUDGET, ACTION_END, UNIT_END]));
        assert!(sink.events.is_empty() && state.spoken);
        assert_eq!(sink.chunks, [1]);
        assert_eq!(state.payload.len(), 24);
        model.script.extend([LISTEN, 5, SLOT_END, CALL_END, EOS, LISTEN]);
        state.unit(&mut model, &pcm, &mut sink).unwrap();
        assert_eq!(sink.words, [4, 5]);
        assert_eq!(sink.finished, 0);
        assert_eq!(sink.events, [OmniEvent::ToolCall {
            call_id: 1, name: "lookup".into(), arguments: r#"{"place":"Paris"}"#.into(),
        }]);
        assert!(state.result(&model, 2, "wrong call").is_err());
        state.result(&model, 1, "ok").unwrap();
        assert!(state.result(&model, 1, "duplicate").is_err());
        let before = model.batches.len();
        // The audio-only batch ends before the input event. Its prediction
        // is discarded when the host supplies the complete response slot.
        model.script.extend([248148, LISTEN, 6, TURN_END, NONE, LISTEN]);
        state.unit(&mut model, &pcm, &mut sink).unwrap();
        assert_eq!(&model.batches[before..before + 2], &[13, 12]);
        let wire = [248148, 248150, 248152, 49, 248153, 248066, 111, 107, 248067, 248151, 248149, 248159];
        assert!(model.ids.windows(wire.len()).any(|w| w == wire));
        assert!(model.script.is_empty());
        assert_eq!(sink.words, [4, 5, 6]);
        assert_eq!(sink.chunks, [1, 2]);
        assert_eq!(sink.finished, 1);
        assert_eq!(sink.events.len(), 1);
        assert!(!state.spoken);
        assert_eq!(model.position(), model.engaged);
    }

    #[test]
    fn listening_call_prevents_silent_eviction_until_result() {
        let mut model = Mock::new();
        let mut state = Duplex::new(&mut model, "", SCHEMA, 0.3).unwrap();
        let mut sink = Capture::default();
        let pcm = [0.; SECOND];
        model.script.extend([LISTEN, CALL, 9, CALL_END, EOS, LISTEN]);
        state.unit(&mut model, &pcm, &mut sink).unwrap();
        for _ in 0..10 {
            model.script.extend([LISTEN, NONE, LISTEN]);
            state.unit(&mut model, &pcm, &mut sink).unwrap();
        }
        assert_eq!(model.restores, 0);
        assert!(matches!(sink.events.as_slice(), [OmniEvent::ToolCall { call_id: 1, .. }]));
        state.cancel(&mut model).unwrap();
        assert!(state.result(&model, 1, "late").is_err());
        assert_eq!(model.position(), model.engaged);
        assert!(model.prime());
        model.ids.clear();
        state.reconfigure(&mut model, "", SCHEMA).unwrap();
        model.script.extend([LISTEN, CALL, 9, CALL_END, EOS, LISTEN]);
        state.unit(&mut model, &pcm, &mut sink).unwrap();
        assert_eq!(state.outstanding, [2]);
        assert!(state.result(&model, 1, "stale").is_err());
    }

    #[test]
    fn spoken_budget_and_pad_continue_the_same_turn_then_compact_on_commit() {
        let mut model = Mock::new();
        let mut state = Duplex::new(&mut model, "", "", 0.3).unwrap();
        let mut sink = Capture::default();
        let pcm = [0.; SECOND];
        model.script.push_back(SPEAK);
        model.script.extend([7; SPOKEN_LIMIT + 1]);
        model.script.push_back(LISTEN);
        state.unit(&mut model, &pcm, &mut sink).unwrap();
        assert_eq!(sink.words, [7; SPOKEN_LIMIT]);
        assert_eq!(sink.chunks, [SPOKEN_LIMIT]);
        assert!(model.ids.ends_with(&[7, SLOT_END, SPOKEN_END, ACTION, NONE, ACTION_END, UNIT_END]));
        model.script.extend([LISTEN, PAD, LISTEN]);
        state.unit(&mut model, &pcm, &mut sink).unwrap();
        assert!(model.ids.ends_with(&[SPEAK, PAD, SLOT_END, SPOKEN_END, ACTION, NONE, ACTION_END, UNIT_END]));
        assert!(state.spoken && model.engaged == model.prefix);
        assert_eq!(sink.finished, 0);
        for i in 0..130 {
            model.script.extend([SPEAK, 10 + i, TURN_END, LISTEN]);
            state.unit(&mut model, &pcm, &mut sink).unwrap();
            assert_eq!(model.position(), model.engaged);
            assert!(model.position() <= COMPACT);
        }
        assert_eq!(sink.finished, 130);
        assert!(model.restores > 0 && model.high <= CONTEXT);
        assert_eq!(state.recent.len(), 6);
        for (i, turn) in state.recent.iter().enumerate() {
            assert_eq!(turn, &[134 + i as i32, 10]);
        }
    }

    #[test]
    fn short_listens_evict_after_twenty_units_and_tool_payloads_can_be_retried() {
        let mut model = Mock::new();
        let mut state = Duplex::new(&mut model, "", SCHEMA, 0.3).unwrap();
        let mut sink = Capture::default();
        for _ in 0..20 {
            model.script.extend([LISTEN, NONE, LISTEN]);
            state.unit(&mut model, &[0.; 10 * BLOCK], &mut sink).unwrap();
        }
        assert!(matches!(sink.events.last(), Some(OmniEvent::SilentWindowEvicted)));
        assert_eq!(model.restores, 1);
        state.outstanding.push(7);
        assert!(state.result(&model, 7, &"a".repeat(CONTEXT)).is_err());
        assert!(state.results.is_empty());
        state.result(&model, 7, "ok").unwrap();
        assert!(state.outstanding.is_empty());
    }

    #[test]
    fn framer_primes_once_and_remembers_a_tail_across_unit_boundaries() {
        for adaptive in [false, true] {
            let mut frames = Framer::new(adaptive, 0.01);
            loop {
                frames.input().fill(0.1);
                if frames.advance() { break }
            }
            assert_eq!(frames.samples().len(), 16560);
            frames.begin(false);
            loop {
                frames.input().fill(0.);
                if frames.advance() { break }
            }
            assert_eq!(frames.samples().len(), if adaptive { 10 * BLOCK } else { SECOND });
            frames.begin(false);
            loop {
                frames.input().fill(0.);
                if frames.advance() { break }
            }
            assert_eq!(frames.samples().len(), if adaptive { 10 * BLOCK } else { SECOND });
            frames.begin(false);
            loop {
                frames.input().fill(0.);
                if frames.advance() { break }
            }
            assert_eq!(frames.samples().len(), SECOND);
            frames.begin(false);
            for i in 0..50 {
                frames.input().fill(if i < 20 { 0.1 } else { 0. });
                if frames.advance() { break }
            }
            assert_eq!(frames.samples().len(), if adaptive { 27 * BLOCK } else { SECOND });
        }
    }

    #[test]
    fn published_prompt_segments_have_the_pinned_bytes() {
        for (text, expected) in [
            (PREFIX, "7e59269f3e0c15db55b251d8ed73b61bfafdda6f11008d6717fa4e987691632f"),
            (PREAMBLE, "414a5b46eeec83887aa497defa8db2d2ddb938de5aaeb8face2bcb2c0908c7a8"),
            (GUIDELINES, "bd6205a19e6a66e71bd7618b7e4789b99395e3487e1495d2eb580eabfc086b09"),
        ] {
            assert_eq!(crate::sha256::sha256_hex(text.as_bytes()), expected);
        }
    }
}
