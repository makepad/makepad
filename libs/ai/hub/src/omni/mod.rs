//! Resident MiniCPM-o voice. Feed post-echo-cancellation 16 kHz mono samples,
//! drain 24 kHz mono playback separately from control events. No chat session
//! receives microphone audio. Only the host can execute a validated tool call.

mod tdm;
mod worker;

pub use worker::OmniVoiceSession;
pub use crate::speech::WakeHook;
use crate::speech::{kokoro_bank::KokoroBank, weights};
use std::path::{Path, PathBuf};

pub const INPUT_HZ: u32 = 16_000;
pub const OUTPUT_HZ: u32 = 24_000;
pub const HIDDEN_WIDTH: usize = 2048;

pub struct OmniVoiceConfig {
    pub thinker: PathBuf,
    pub encoder: PathBuf,
    pub cache: PathBuf,
    pub voice: String,
    /// Host task and identity, encoded as ordinary text after the duplex prefix.
    pub task: String,
    /// A JSON array of OpenAI function definitions. Empty disables tools.
    pub tools_json: String,
    pub early_flush: bool,
    pub speak_threshold: f32,
    /// RMS threshold for speech on post-AEC input. Used only for framing.
    pub speech_rms: f32,
    /// Two consecutive 20 ms frames over this RMS interrupt playback.
    /// Use None if the host provides its own barge-in detector.
    pub barge_rms: Option<f32>,
    pub wake: Option<WakeHook>,
}

impl OmniVoiceConfig {
    pub fn from_cache(cache: &Path, model_id: &str) -> Result<Self, String> {
        let model = crate::registry::embedded_registry().find(model_id)
            .filter(|m| m.backend == "omni").ok_or_else(|| format!("unknown omni model {model_id}"))?;
        let path = |role| model.file_by_role(role).map(|file| file.dest_path(cache))
            .ok_or_else(|| format!("{model_id} is missing {role}"));
        Ok(Self::new(cache, path("llm-gguf")?, path("audio-encoder")?))
    }

    pub fn new(cache: &Path, thinker: PathBuf, encoder: PathBuf) -> Self {
        Self {
            thinker, encoder, cache: cache.to_owned(),
            voice: weights::KOKORO_DEFAULT_VOICE.into(), task: String::new(), tools_json: String::new(),
            early_flush: true, speak_threshold: 0.3, speech_rms: 0.008, barge_rms: Some(0.035), wake: None,
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum OmniEvent {
    Ready,
    SilentUnitDropped,
    SilentWindowEvicted,
    SpeechStarted { utterance_id: u64 },
    /// Generation has finished. Audio may still be queued for playback.
    SpeechEnded { utterance_id: u64 },
    BargeIn { utterance_id: u64 },
    ToolCall { call_id: u64, name: String, arguments: String },
    Warning(String),
    Error(String),
}

/// Worker-owned renderer. Only ordinary tokens from the spoken slot arrive
/// here. Send mono 24 kHz chunks to the sink as soon as they are available.
pub trait OmniVoiceOutput {
    fn token(&mut self, id: i32, hidden: &[f32; HIDDEN_WIDTH], text: &str,
        pcm: &mut dyn FnMut(&[f32])) -> Result<(), String>;
    /// Render a completed spoken slot without ending the current turn.
    fn flush_chunk(&mut self, _pcm: &mut dyn FnMut(&[f32])) -> Result<(), String> { Ok(()) }
    fn finish(&mut self, pcm: &mut dyn FnMut(&[f32])) -> Result<(), String>;
    fn cancel(&mut self);
}

/// The Talker consumes each token's own normalized LM-head input, including
/// tokens whose UTF-8 bytes don't yet complete a character.
pub trait NativeToken2Wav {
    fn push_token(&mut self, token_id: i32, hidden_state: &[f32; HIDDEN_WIDTH],
        pcm: &mut dyn FnMut(&[f32])) -> Result<(), String>;
    fn flush_chunk(&mut self, _pcm: &mut dyn FnMut(&[f32])) -> Result<(), String> { Ok(()) }
    fn flush(&mut self, pcm: &mut dyn FnMut(&[f32])) -> Result<(), String>;
    fn reset(&mut self);
}

impl<T: NativeToken2Wav> OmniVoiceOutput for T {
    fn token(&mut self, id: i32, hidden: &[f32; HIDDEN_WIDTH], _: &str,
        pcm: &mut dyn FnMut(&[f32])) -> Result<(), String> {
        self.push_token(id, hidden, pcm)
    }
    fn flush_chunk(&mut self, pcm: &mut dyn FnMut(&[f32])) -> Result<(), String> {
        NativeToken2Wav::flush_chunk(self, pcm)
    }
    fn finish(&mut self, pcm: &mut dyn FnMut(&[f32])) -> Result<(), String> {
        self.flush(pcm)
    }
    fn cancel(&mut self) { self.reset() }
}

#[cfg(feature = "omni-token2wav")]
mod native {
    use super::{NativeToken2Wav, HIDDEN_WIDTH, OUTPUT_HZ};
    use makepad_ai_speech::token2wav::{Token2WavPipeline, PACKET_SAMPLES, SAMPLE_RATE};

    const _: () = assert!(SAMPLE_RATE == OUTPUT_HZ as usize);

    fn drain(pipe: &mut Token2WavPipeline, pcm: &mut dyn FnMut(&[f32])) -> Result<(), String> {
        let mut packet = [0.; PACKET_SAMPLES];
        loop {
            let n = pipe.read_pcm(&mut packet)?;
            if n == 0 { return Ok(()) }
            pcm(&packet[..n]);
        }
    }

    impl NativeToken2Wav for Token2WavPipeline {
        fn push_token(&mut self, id: i32, hidden: &[f32; HIDDEN_WIDTH],
            pcm: &mut dyn FnMut(&[f32])) -> Result<(), String> {
            self.push_spoken_token(id as u32, hidden)?;
            drain(self, pcm)
        }

        fn flush_chunk(&mut self, pcm: &mut dyn FnMut(&[f32])) -> Result<(), String> {
            Token2WavPipeline::flush_chunk(self);
            drain(self, pcm)
        }

        fn flush(&mut self, pcm: &mut dyn FnMut(&[f32])) -> Result<(), String> {
            self.finish_turn();
            drain(self, pcm)?;
            self.reset();
            Ok(())
        }

        fn reset(&mut self) { Token2WavPipeline::reset(self); }
    }
}

pub struct KokoroVoiceOutput {
    bank: KokoroBank,
    pack: PathBuf,
    voice: String,
    clause: String,
    first: bool,
}

impl KokoroVoiceOutput {
    /// Load and warm on the worker before signalling Ready.
    pub fn load(cache: &Path, voice: &str) -> Result<Self, String> {
        let voice = crate::kokoro_backend::normalize_voice(voice).map_err(|e| e.to_string())?;
        let tts = cache.join("tts");
        let find = |name: &str| Some(tts.join(name)).filter(|p| p.is_file());
        let model = find(weights::KOKORO_MODEL_FILE).or_else(weights::kokoro_model_path)
            .ok_or("omni voice requires the installed Kokoro model")?;
        let pack = find(&format!("{voice}.mkvoice")).or_else(|| weights::kokoro_voice_path(&voice))
            .ok_or_else(|| format!("missing Kokoro voice {voice}"))?;
        let zh = find(weights::KOKORO_ZH_MODEL_FILE).or_else(weights::kokoro_zh_model_path);
        let mut output = Self {
            bank: KokoroBank::new(model, zh), pack, voice,
            clause: String::with_capacity(256), first: true,
        };
        output.clause.push_str("Hello.");
        output.finish(&mut |_| {})?;
        Ok(output)
    }

    fn render(&mut self, end: usize, pcm: &mut dyn FnMut(&[f32])) -> Result<(), String> {
        let text = self.clause[..end].trim();
        if text.chars().any(|c| c.is_alphanumeric()) {
            #[cfg(test)]
            let clock = std::time::Instant::now();
            let audio = self.bank.synthesize_streaming(&self.voice, &|_| Some(self.pack.clone()),
                text, 1.0, &mut |_, _| true, pcm)?;
            #[cfg(test)]
            eprintln!("omni kokoro first={} samples={} synth_ms={:.3}",
                self.first, audio.samples.len(), clock.elapsed().as_secs_f64() * 1000.);
            if audio.sample_rate != OUTPUT_HZ { return Err("expected 24 kHz Kokoro output".into()) }
            self.first = false;
        }
        self.clause.drain(..end);
        Ok(())
    }
}

impl OmniVoiceOutput for KokoroVoiceOutput {
    fn token(&mut self, _: i32, _: &[f32; HIDDEN_WIDTH], text: &str,
        pcm: &mut dyn FnMut(&[f32])) -> Result<(), String> {
        // A new word confirms the preceding BPE word is complete.
        let words = if self.first { 2 } else { 8 };
        if text.starts_with(char::is_whitespace) && self.clause.split_whitespace().count() >= words {
            self.render(self.clause.len(), pcm)?;
        }
        self.clause.push_str(text);
        if self.clause.ends_with(['.', ',', '!', '?', ':', '。', '！', '？', '，', '\n']) || self.clause.len() >= 256 {
            self.render(self.clause.len(), pcm)?;
        }
        Ok(())
    }

    fn finish(&mut self, pcm: &mut dyn FnMut(&[f32])) -> Result<(), String> {
        self.render(self.clause.len(), pcm)?;
        self.first = true;
        Ok(())
    }

    fn cancel(&mut self) {
        self.clause.clear();
        self.first = true;
    }
}

mod tools {
    use crate::local_llm::check_call_name;
    use makepad_strict_json::{parse_depth, Value, TOOL_JSON_DEPTH};

    pub(super) struct Tools {
        functions: Vec<Value>,
        definitions: String,
    }

    impl Tools {
        pub(super) fn parse(tools_json: &str) -> Result<Self, String> {
            let json = if tools_json.trim().is_empty() { "[]" } else { tools_json };
            let Value::Arr(tools) = parse_depth(json.as_bytes(), TOOL_JSON_DEPTH)? else {
                return Err("expected an array of function tools".into());
            };
            let mut functions: Vec<Value> = Vec::with_capacity(tools.len());
            let mut definitions = String::from("<tools>\n[");
            for tool in tools {
                if tool.get("type").and_then(Value::as_str) != Some("function") {
                    return Err("expected a function tool".into());
                }
                let Value::Obj(fields) = tool else { return Err("invalid tool".into()) };
                let (_, mut function) = fields.into_iter().find(|(k, _)| k == "function").ok_or("missing function")?;
                let Value::Obj(fields) = &mut function else { return Err("invalid function".into()) };
                fields.retain(|(_, v)| !v.is_null());
                fields.sort_by_key(|(k, _)| match k.as_str() {
                    "name" => 0, "description" => 1, "parameters" => 2, _ => 3,
                });
                let name = function.get("name").and_then(Value::as_str).ok_or("missing function name")?;
                check_call_name(name)?;
                if function.get("description").is_some_and(|v| v.as_str().is_none()) ||
                    function.get("strict").is_some_and(|v| v.as_bool().is_none()) {
                    return Err(format!("invalid definition of {name}"));
                }
                if functions.iter().any(|f| f.get("name") == function.get("name")) {
                    return Err(format!("duplicate function {name}"));
                }
                if let Some(schema) = function.get("parameters") {
                    if !matches!(schema, Value::Obj(_)) || schema.get("type").is_some_and(|v| v.as_str() != Some("object")) {
                        return Err(format!("expected object parameters for {name}"));
                    }
                    if let Some(props) = schema.get("properties") {
                        let Value::Obj(props) = props else { return Err("invalid tool properties".into()) };
                        for (key, prop) in props {
                            check_call_name(key)?;
                            if !matches!(prop, Value::Obj(_)) { return Err(format!("invalid schema for {key}")) }
                        }
                    }
                    if let Some(required) = schema.get("required") {
                        for key in required.as_arr().ok_or("invalid required list")? {
                            let key = key.as_str().ok_or("invalid required name")?;
                            if schema.get("properties").and_then(|props| props.get(key)).is_none() {
                                return Err(format!("undeclared required parameter {key}"));
                            }
                        }
                    }
                }
                if !functions.is_empty() { definitions.push_str(", "); }
                definitions.push_str(r#"{"type": "function", "function": "#);
                // Preserve the publisher's JSON spacing without touching quoted text.
                let (mut quoted, mut escaped) = (false, false);
                for ch in function.to_json().chars() {
                    definitions.push(ch);
                    if escaped { escaped = false; } else if ch == '\\' { escaped = true; }
                    else if ch == '"' { quoted = !quoted; }
                    else if !quoted && matches!(ch, ',' | ':') { definitions.push(' '); }
                }
                definitions.push('}');
                functions.push(function);
            }
            definitions.push_str("]\n</tools>\n");
            Ok(Self { functions, definitions })
        }

        pub(super) fn definitions(&self) -> Option<&str> {
            (!self.functions.is_empty()).then_some(&self.definitions)
        }

        /// Parse exactly one closed minicpm4_xml body between the two call IDs.
        pub(super) fn call(&self, xml: &str) -> Result<(String, String), String> {
            let mut body = xml.trim().strip_suffix("</function>").ok_or("unclosed function")?;
            let name = tag(&mut body, "<function name=\"")?;
            let function = self.functions.iter().find(|f| f.get("name").and_then(Value::as_str) == Some(name))
                .ok_or_else(|| format!("unknown function {name}"))?;
            let schema = function.get("parameters");
            let properties = schema.and_then(|s| s.get("properties"));
            let mut args: Vec<(String, Value)> = Vec::new();
            while !body.trim_start().is_empty() {
                let key = tag(&mut body, "<param name=\"")?;
                let prop = properties.and_then(|p| p.get(key)).ok_or_else(|| format!("unknown parameter {key}"))?;
                if args.iter().any(|(k, _)| k == key) { return Err(format!("duplicate parameter {key}")) }
                let text = parameter_text(&mut body)?;
                let value = if allows(prop, "string") {
                    Value::Str(text)
                } else {
                    parse_depth(text.as_bytes(), TOOL_JSON_DEPTH)?
                };
                args.push((key.to_owned(), value));
            }
            let args = Value::Obj(args);
            if schema.is_some_and(|s| !valid(s, &args)) { return Err(format!("invalid arguments for {name}")) }
            Ok((name.to_owned(), args.to_json()))
        }
    }

    fn allows(schema: &Value, kind: &str) -> bool {
        let matches = |t: &Value| t.as_str() == Some(kind) || (kind == "integer" && t.as_str() == Some("number"));
        match schema.get("type") {
            None => true,
            Some(Value::Arr(types)) => types.iter().any(matches),
            Some(t) => matches(t),
        }
    }

    fn valid(schema: &Value, value: &Value) -> bool {
        if schema.get("enum").is_some_and(|v| !v.as_arr().is_some_and(|items| items.contains(value))) { return false }
        let kind = match value {
            Value::Null => "null",
            Value::Bool(_) => "boolean",
            Value::Str(_) => "string",
            Value::Int(_) => "integer",
            Value::F64(_) => "number",
            Value::Arr(items) => {
                if schema.get("items").is_some_and(|s| !items.iter().all(|v| valid(s, v))) { return false }
                "array"
            }
            Value::Obj(fields) => {
                if let Some(required) = schema.get("required") {
                    let Some(keys) = required.as_arr() else { return false };
                    if keys.iter().any(|k| k.as_str().and_then(|k| value.get(k)).is_none()) { return false }
                }
                for (key, item) in fields {
                    match schema.get("properties").and_then(|p| p.get(key)) {
                        Some(s) if !valid(s, item) => return false,
                        None if schema.get("additionalProperties") == Some(&Value::Bool(false)) => return false,
                        _ => {}
                    }
                }
                "object"
            }
        };
        allows(schema, kind)
    }

    fn tag<'a>(body: &mut &'a str, prefix: &str) -> Result<&'a str, String> {
        let (name, rest) = body.trim_start().strip_prefix(prefix).and_then(|s| s.split_once("\">")).ok_or("invalid tool tag")?;
        check_call_name(name)?;
        if name.contains('"') { return Err("invalid tool attribute".into()) }
        *body = rest;
        Ok(name)
    }

    fn parameter_text(body: &mut &str) -> Result<String, String> {
        let mut text = String::new();
        loop {
            let input = *body;
            let end = input.find(['<', '&']).ok_or("unclosed parameter")?;
            text.push_str(&input[..end]);
            let tail = &input[end..];
            if let Some(rest) = tail.strip_prefix("</param>") {
                *body = rest;
                return Ok(text);
            } else if let Some(cdata) = tail.strip_prefix("<![CDATA[") {
                let (part, rest) = cdata.split_once("]]>").ok_or("unclosed CDATA")?;
                text.push_str(part);
                *body = rest;
            } else {
                let (entity, rest) = tail.strip_prefix('&').and_then(|s| s.split_once(';')).ok_or("invalid parameter XML")?;
                text.push(match entity {
                    "amp" => '&', "lt" => '<', "gt" => '>', "quot" => '"', "apos" => '\'',
                    _ => entity.strip_prefix("#x").and_then(|n| u32::from_str_radix(n, 16).ok())
                        .or_else(|| entity.strip_prefix('#')?.parse().ok()).and_then(char::from_u32).ok_or("invalid XML entity")?,
                });
                *body = rest;
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::Tools;

        const LOOKUP: &str = r#"[{"type":"function","function":{"name":"lookup","parameters":{"type":"object",
            "properties":{"place":{"type":"string"},"count":{"type":"integer"},"codes":{"type":"array","items":{"type":"boolean"}}},
            "required":["place"]}}}]"#;

        #[test]
        fn fc_tool_definitions() {
            assert_eq!(Tools::parse("").unwrap().definitions(), None);
            assert_eq!(Tools::parse("[]").unwrap().definitions(), None);
            let tools = Tools::parse(r#"[{"function":{"parameters":null,"description":"café: a,b","name":"read"},"type":"function"}]"#).unwrap();
            assert_eq!(tools.definitions(), Some("<tools>\n[{\"type\": \"function\", \"function\": {\"name\": \"read\", \"description\": \"café: a,b\"}}]\n</tools>\n"));
            assert_eq!(tools.call(r#"<function name="read"></function>"#).unwrap().1, "{}");
            assert!(Tools::parse(r#"[{"type":"function","function":{"name":"read","parameters":[]}}]"#).is_err());
        }

        #[test]
        fn fc_parameters_preserve_xml_text_and_json_types() {
            let tools = Tools::parse(LOOKUP).unwrap();
            let (name, args) = tools.call(r#"<function name="lookup">
                <param name="place">A&amp;B<![CDATA[</param>]]>&#x21;</param>
                <param name="count">2</param><param name="codes">[true, false]</param></function>"#).unwrap();
            assert_eq!(name, "lookup");
            assert_eq!(args, r#"{"place":"A&B</param>!","count":2,"codes":[true,false]}"#);
        }

        #[test]
        fn fc_rejects_bad_calls_before_dispatch() {
            let tools = Tools::parse(LOOKUP).unwrap();
            let start = r#"<function name="lookup"><param name="place">Paris</param>"#;
            for bad in ["", "<param>", r#"<param name="place">again</param></function>"#,
                r#"<param name="unknown">1</param></function>"#, r#"<param name="count">2.5</param></function>"#,
                r#"<param name="codes">[0]</param></function>"#, "</function></function>"] {
                assert!(tools.call(&format!("{start}{bad}")).is_err());
            }
            assert!(tools.call(r#"<function name="lookup"></function>"#).is_err());
            assert!(tools.call(r#"<function name="other"></function>"#).is_err());
        }
    }
}
