//! Blocking feed sessions. Open, drive and drop these on the stream's worker.

use makepad_ai_hub::client::{mark_if_fleet, ContentProvider, LocalService};
use makepad_ai_hub::http_client::{http_fetch_no_redirect, HttpClientRequest};
use makepad_ai_hub::protocol::RealtimeRequestJson;
use makepad_ai_hub::realtime_wire::{self as wire, FrameHeader, FrameKind, RealtimeOpenResponse};
use makepad_ai_hub::web_socket::{HubWebSocket, HubWsCloser};
use makepad_network::web_socket_parser::WebSocketMessage;
use makepad_network::WsSend;
use makepad_strict_json::{self as json, Value};
use makepad_widgets_core::makepad_micro_serde::SerJson;
use std::collections::VecDeque;
use std::io::ErrorKind;
use std::time::{Duration, Instant};

pub const DIFFUSION_MODEL: &str = "flux2-klein-4b";
pub const MATTE_MODEL: &str = "birefnet-hr";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveArithmetic {
    Stored,
    Fast,
}

#[derive(Clone, Debug)]
pub struct RealtimeOpenParams {
    pub model: String,
    pub width: u32,
    pub height: u32,
    pub prompt: String,
    pub steps: u32,
    pub strength: f32,
    pub seed: u64,
    pub output_gray8: bool,
    pub arithmetic: LiveArithmetic,
    pub text_rows: Option<u32>,
    pub idle_timeout_s: u64,
    /// Set for fleet failover. A queued session could occupy another stream's GPU.
    pub reject_when_busy: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum RealtimeOpenError {
    /// The hub confirmed it created no job. The caller can try another GPU.
    Busy(String),
    Failed(String),
}

impl std::fmt::Display for RealtimeOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy(reason) | Self::Failed(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for RealtimeOpenError {}

#[derive(Debug, PartialEq, Eq)]
pub enum LiveOutputFrame {
    Rgb { width: u32, height: u32, data: Vec<u8>, frame_index: u32 },
    Gray8 { width: u32, height: u32, data: Vec<u8>, frame_index: u32 },
}

/// Latest stats received before the frame. The first frame may precede any stats.
#[derive(Clone, Copy, Debug, Default)]
pub struct LiveTiming {
    pub frame_ms: f64,
    pub model_ms: f64,
    pub text_encode_ms: f64,
    pub prep_ms: f64,
    pub encode_ms: f64,
    pub denoise_ms: f64,
    pub decode_ms: f64,
    /// Time spent in this call to recv_next, including waiting for partial messages.
    pub wall: Duration,
}

enum Incoming {
    Frame(LiveOutputFrame),
    Stats(LiveTiming),
}

fn parse_message(message: WebSocketMessage<'_>) -> Result<Option<Incoming>, String> {
    let bytes = match message {
        WebSocketMessage::Binary(bytes) if wire::is_frame_message(bytes) => {
            let (header, payload) = wire::decode_frame(bytes).map_err(|e| e.to_string())?;
            let width = u32::from(header.width);
            let height = u32::from(header.height);
            let frame_index = header.frame_index;
            let frame = match header.kind {
                FrameKind::Raw => LiveOutputFrame::Rgb { width, height, data: payload.to_vec(), frame_index },
                FrameKind::Gray8 => LiveOutputFrame::Gray8 { width, height, data: payload.to_vec(), frame_index },
                other => return Err(format!("unexpected realtime frame kind {other:?}")),
            };
            return Ok(Some(Incoming::Frame(frame)));
        }
        WebSocketMessage::Binary(bytes) => bytes.as_slice(),
        WebSocketMessage::Text(text) => text.as_bytes(),
        _ => return Ok(None), // The transport handles ping, pong and close.
    };
    let msg = json::parse(bytes).map_err(|e| format!("realtime message: {e}"))?;
    match msg.get("type").and_then(Value::as_str) {
        Some("stats") => {
            let number = |value: Option<&Value>| match value {
                Some(Value::F64(v)) => *v,
                Some(Value::Int(v)) => *v as f64,
                _ => 0.0,
            };
            let stage = |key| number(msg.get("stage_ms").and_then(|s| s.get(key)));
            Ok(Some(Incoming::Stats(LiveTiming {
                frame_ms: number(msg.get("frame_ms")),
                model_ms: stage("model"),
                text_encode_ms: stage("text_encode"),
                prep_ms: stage("prep"),
                encode_ms: stage("encode"),
                denoise_ms: stage("denoise"),
                decode_ms: stage("decode"),
                wall: Duration::ZERO,
            })))
        }
        Some("error" | "stopped") => Err(format!("realtime: {}", msg.to_json())),
        _ => Ok(None),
    }
}

#[derive(Default)]
struct Inbox {
    pending: VecDeque<Result<Incoming, String>>,
    last_timing: LiveTiming,
}

impl Inbox {
    fn push(&mut self, message: WebSocketMessage<'_>) {
        if let Some(event) = parse_message(message).transpose() {
            self.pending.push_back(event);
        }
    }

    fn next_frame(&mut self, started: Instant) -> Result<Option<(LiveOutputFrame, LiveTiming)>, String> {
        while let Some(event) = self.pending.pop_front() {
            match event? {
                Incoming::Stats(timing) => self.last_timing = timing,
                Incoming::Frame(frame) => {
                    let timing = LiveTiming { wall: started.elapsed(), ..self.last_timing };
                    return Ok(Some((frame, timing)));
                }
            }
        }
        Ok(None)
    }
}

pub struct RealtimeClient {
    base_url: String,
    job_id: String,
    ws: HubWebSocket,
    sent: u32,
    inbox: Inbox,
}

impl RealtimeClient {
    pub fn open(base_url: &str, params: &RealtimeOpenParams) -> Result<Self, RealtimeOpenError> {
        use RealtimeOpenError::Failed;
        if !params.strength.is_finite() {
            return Err(Failed("realtime strength must be finite".into()));
        }
        let base_url = base_url.trim_end_matches('/');
        let body = RealtimeRequestJson {
            model: params.model.clone(),
            width: Some(params.width),
            height: Some(params.height),
            prompt: Some(params.prompt.clone()),
            steps: Some(params.steps),
            strength: Some(f64::from(params.strength)),
            seed: Some(params.seed),
            loop_mode: Some("feed".into()),
            input_encoding: Some("raw".into()),
            output_encoding: Some(if params.output_gray8 { "gray8" } else { "raw" }.into()),
            arithmetic: Some(match params.arithmetic {
                LiveArithmetic::Stored => "stored",
                LiveArithmetic::Fast => "fast",
            }.into()),
            text_rows: params.text_rows,
            idle_timeout_s: Some(params.idle_timeout_s),
            queue_policy: Some(if params.reject_when_busy { "reject" } else { "queue" }.into()),
            ..Default::default()
        }.serialize_json();
        mark_if_fleet(base_url);
        let response = http_fetch_no_redirect(&HttpClientRequest::post(
            &format!("{base_url}/realtime"), "application/json", body.as_bytes(),
        )).map_err(|e| Failed(e.to_string()))?;
        let status = response.status;
        // Same control-response size limit as the hub's LocalService.
        let bytes = response.read_body_to_vec(4 * 1024 * 1024).map_err(|e| Failed(e.to_string()))?;
        let (job_id, ws_path) = match wire::classify_realtime_open_response(status, &bytes) {
            RealtimeOpenResponse::Accepted { job_id, ws_path } => (job_id, ws_path),
            RealtimeOpenResponse::Unavailable { reason } => return Err(RealtimeOpenError::Busy(reason)),
            RealtimeOpenResponse::Failed { reason } => return Err(Failed(reason)),
        };
        let ws = HubWebSocket::open(base_url, &ws_path).map_err(|e| {
            let _ = LocalService::new(base_url).cancel(&job_id);
            Failed(e)
        })?;
        Ok(Self { base_url: base_url.into(), job_id, ws, sent: 0, inbox: Inbox::default() })
    }

    pub fn closer(&self) -> Option<HubWsCloser> {
        self.ws.closer().ok()
    }

    pub fn send_rgb(&mut self, width: u16, height: u16, rgb: &[u8]) -> Result<(), String> {
        if width == 0 || height == 0 || rgb.len() as u64 != u64::from(width) * u64::from(height) * 3 {
            return Err(format!("invalid RGB frame: {width}x{height}, {} bytes", rgb.len()));
        }
        let header = FrameHeader { kind: FrameKind::Raw, width, height, frame_index: self.sent };
        self.ws.send(WsSend::Binary(wire::encode_frame(header, rgb))).map_err(|e| e.to_string())?;
        self.sent = self.sent.wrapping_add(1);
        Ok(())
    }

    pub fn update_control(&mut self, prompt: Option<&str>, steps: Option<u32>, strength: Option<f32>, size: Option<(u32, u32)>) -> Result<(), String> {
        let strength = strength.filter(|s| s.is_finite());
        if (prompt, steps, strength, size) == (None, None, None, None) {
            return Ok(());
        }
        let mut fields = vec![("type", json::s("control"))];
        if let Some(p) = prompt { fields.push(("prompt", json::s(p))); }
        if let Some(s) = steps { fields.push(("steps", Value::Int(s.into()))); }
        if let Some(s) = strength { fields.push(("strength", Value::F64(s.into()))); }
        if let Some((w, h)) = size {
            fields.push(("width", Value::Int(w.into())));
            fields.push(("height", Value::Int(h.into())));
        }
        self.ws.send(WsSend::Text(json::obj(fields).to_json())).map_err(|e| e.to_string())
    }

    pub fn recv_next(&mut self, timeout: Duration) -> Result<Option<(LiveOutputFrame, LiveTiming)>, String> {
        let started = Instant::now();
        loop {
            if let Some(frame) = self.inbox.next_frame(started)? { return Ok(Some(frame)); }
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() { return Ok(None); }
            self.ws.set_read_timeout(remaining);
            match self.ws.read(|message| self.inbox.push(message)) {
                Ok(()) => {}
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {}
                // A close/error can share a read with the last valid frame.
                Err(e) => self.inbox.pending.push_back(Err(e.to_string())),
            }
        }
    }
}

impl Drop for RealtimeClient {
    fn drop(&mut self) {
        let _ = self.ws.send(WsSend::Text(r#"{"type":"stop"}"#.into()));
        let _ = LocalService::new(&self.base_url).cancel(&self.job_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesced_frames_stats_and_stop_are_delivered_in_wire_order() {
        let started = Instant::now();
        let mut inbox = Inbox::default();
        for (index, kind, pixels) in [(0, FrameKind::Raw, &[1, 2, 3][..]), (1, FrameKind::Gray8, &[4][..])] {
            let mut bytes = wire::encode_frame(FrameHeader { kind, width: 1, height: 1, frame_index: index }, pixels);
            inbox.push(WebSocketMessage::Binary(&mut bytes));
            if index == 0 {
                inbox.push(WebSocketMessage::Binary(&mut br#"{"type":"stats","frame_ms":12.5,"stage_ms":{"model":10}}"#.to_vec()));
            }
        }
        inbox.push(WebSocketMessage::Text(r#"{"type":"stopped","reason":"finished"}"#));
        let (first, timing) = inbox.next_frame(started).unwrap().unwrap();
        assert_eq!(first, LiveOutputFrame::Rgb { width: 1, height: 1, frame_index: 0, data: vec![1, 2, 3] });
        assert_eq!(timing.frame_ms, 0.0, "a frame can arrive before its stats");
        let (second, timing) = inbox.next_frame(started).unwrap().unwrap();
        assert_eq!(second, LiveOutputFrame::Gray8 { width: 1, height: 1, frame_index: 1, data: vec![4] });
        assert_eq!((timing.frame_ms, timing.model_ms), (12.5, 10.0));
        assert!(inbox.next_frame(started).unwrap_err().contains("finished"));
        inbox.push(WebSocketMessage::Binary(&mut br#"{"type":"error","message":"ended"}"#.to_vec()));
        assert!(inbox.next_frame(started).unwrap_err().contains("ended"));
    }
}
