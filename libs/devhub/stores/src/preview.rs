//! Interactive design previews for the user: an agent sends a `.splash` mockup (the source inline,
//! so nothing needs to read the agent's files), aires renders it in a sandbox and the user says
//! Approve, Reject or why not. A store of its own (`preview.jsonl`) and a service of its own
//! (`preview`): nothing here touches a question or its answers ([`crate::ask`]).
//!
//! A verdict records the caller's source via [`crate::askpeer`] (`aires`, `cli`, or `jit` when
//! sent from an agent-owned JIT app window) and binds to the revision the user looked at. Any lane
//! may add, update or remove a preview. What aires/Town finds when it evaluates one (`report`)
//! tells its author whether the source compiled.

use crate::askpeer::{Judged, Source};
use crate::proto::{hub_record, wall_ms, Record, Sev};
use makepad_remote::json_str;
use makepad_strict_json::{obj, parse, s, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub type Publish = Arc<dyn Fn(Record) + Send + Sync>;

/// The question under a preview whose author asked none.
pub const DEFAULT_QUESTION: &str = "Do you approve of this design?";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PreviewStatus {
    #[default]
    Pending,
    Approved,
    Rejected,
    Feedback,
}

impl PreviewStatus {
    pub fn word(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Feedback => "feedback",
        }
    }

    pub fn from_word(word: &str) -> Option<Self> {
        [Self::Pending, Self::Approved, Self::Rejected, Self::Feedback].into_iter().find(|s| s.word() == word)
    }
}

/// Maximum decoded size of an annotated verdict screenshot (8 MiB).
const MAX_VERDICT_PNG_BYTES: usize = 8 * 1024 * 1024;
/// Maximum number of annotations allowed on a single verdict.
const MAX_ANNOTATIONS: usize = 128;
/// Maximum bytes retained for each live progress stream (`working_thought` / `working_stream`).
const MAX_WORKING_STREAM_BYTES: usize = 64 * 1024;
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// One visual pin or drawn region comment on a design preview.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PreviewAnnotation {
    pub num: u32,
    /// Bounding rectangle in preview-canvas layout points (relative to preview top-left)
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    /// Best-effort widget path inside the Splash isolate (e.g. "bar_underline.st_under_on"),
    /// empty if a freehand rect hit no named widget
    pub widget_path: String,
    /// Best-effort visible text on the targeted widget(s) (e.g. "Flush Underline"), empty if none
    pub widget_text: String,
    /// User's comment attached to this pin/rect
    pub comment: String,
}

impl PreviewAnnotation {
    pub fn to_value(&self) -> Value {
        let num_f = |f: f64| Value::F64(if f.is_finite() { f } else { 0.0 });
        obj(vec![
            ("num", number(self.num as u64)),
            ("x", num_f(self.x)),
            ("y", num_f(self.y)),
            ("w", num_f(self.w)),
            ("h", num_f(self.h)),
            ("widget_path", s(&self.widget_path)),
            ("widget_text", s(&self.widget_text)),
            ("comment", s(&self.comment)),
        ])
    }

    pub fn from_value(v: &Value) -> Option<Self> {
        let num = u32::try_from(v.get("num")?.as_u64()?).ok()?;
        let x = as_f64(v.get("x")?)?;
        let y = as_f64(v.get("y")?)?;
        let w = as_f64(v.get("w")?)?;
        let h = as_f64(v.get("h")?)?;
        if w < 0.0 || h < 0.0 {
            return None;
        }
        let str_or_empty = |key: &str| match v.get(key) {
            None | Some(Value::Null) => Some(String::new()),
            Some(val) => val.as_str().map(str::to_string),
        };
        Some(Self {
            num,
            x,
            y,
            w,
            h,
            widget_path: str_or_empty("widget_path")?,
            widget_text: str_or_empty("widget_text")?,
            comment: str_or_empty("comment")?,
        })
    }
}

/// One node in a preview's revision/branchline graph.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PreviewRevision {
    pub rev: u32,
    pub parent_rev: Option<u32>,
    /// Branch name (default `"main"`; forked branches e.g. `"alt-1"`).
    pub branch: String,
    /// Concise timeline label summarizing what changed in this revision.
    pub label: String,
    /// User note or pin summary that produced this revision.
    pub prompt: String,
    /// Suggested viewport in layout points (`[width, height]`).
    pub size: Option<[u32; 2]>,
    pub at_ms: u64,
    /// Stored `.splash` file beside `preview.jsonl` (`preview-revs/<id>-v<rev>.splash`).
    pub source_file: Option<String>,
}

impl PreviewRevision {
    pub fn to_value(&self) -> Value {
        let mut fields = vec![
            ("rev", number(self.rev as u64)),
            ("parent_rev", self.parent_rev.map_or(Value::Null, |r| number(r as u64))),
            ("branch", s(if self.branch.is_empty() { "main" } else { self.branch.as_str() })),
            ("label", s(&self.label)),
            ("prompt", s(&self.prompt)),
            ("size", self.size.map_or(Value::Null, |[w, h]| s(format!("{w}x{h}")))),
            ("at_ms", number(self.at_ms)),
        ];
        if let Some(sf) = &self.source_file {
            fields.push(("source_file", s(sf)));
        }
        obj(fields)
    }

    pub fn from_value(v: &Value) -> Option<Self> {
        let rev = u32::try_from(v.get("rev")?.as_u64()?).ok()?;
        let parent_rev = match v.get("parent_rev") {
            None | Some(Value::Null) => None,
            Some(val) => Some(u32::try_from(val.as_u64()?).ok()?),
        };
        let str_opt = |key: &str| match v.get(key) {
            None | Some(Value::Null) => Some(None),
            Some(val) => val.as_str().map(|t| Some(t.to_string())),
        };
        let branch = str_opt("branch")?.filter(|b| !b.trim().is_empty()).unwrap_or_else(|| "main".into());
        let label = str_opt("label")?.unwrap_or_default();
        let prompt = str_opt("prompt")?.unwrap_or_default();
        let size = match v.get("size") {
            None | Some(Value::Null) => None,
            Some(Value::Str(text)) => {
                let (w, h) = parse_size(text)?;
                Some([w, h])
            }
            Some(Value::Arr(arr)) if arr.len() == 2 => {
                let w = u32::try_from(arr[0].as_u64()?).ok().filter(|&n| n > 0)?;
                let h = u32::try_from(arr[1].as_u64()?).ok().filter(|&n| n > 0)?;
                Some([w, h])
            }
            Some(_) => return None,
        };
        let at_ms = v.get("at_ms").and_then(Value::as_u64).unwrap_or(0);
        let source_file = str_opt("source_file")?.filter(|p| !p.trim().is_empty());
        Some(Self {
            rev,
            parent_rev,
            branch,
            label,
            prompt,
            size,
            at_ms,
            source_file,
        })
    }
}

/// One preview. `source` is empty in a summary (a list or a follow): `show` carries it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PreviewRecord {
    /// `P1`, `P2`, ...
    pub id: String,
    /// Counts up at every update, from 1
    pub rev: u32,
    pub from: String,
    pub title: String,
    pub question: String,
    /// The viewport its author suggests, in layout points
    pub size: Option<(u32, u32)>,
    /// The Splash body
    pub source: String,
    pub created_ms: u64,
    pub updated_ms: u64,
    /// None: this revision has not been evaluated yet
    pub compile_ok: Option<bool>,
    pub compile_errors: Vec<String>,
    pub status: PreviewStatus,
    /// The user's "why not", or their note
    pub verdict_text: Option<String>,
    /// `aires`, `cli`, or `jit`, as the master judged the process that sent the verdict
    pub verdict_source: Option<String>,
    pub verdict_ms: Option<u64>,
    /// Who a tray says gave the verdict ([`crate::askpeer::answered_by`]); None: not said
    pub answered_by: Option<String>,
    /// Numbered visual comments / regions the user placed on the preview
    pub annotations: Vec<PreviewAnnotation>,
    /// Saved annotated PNG screenshot beside the store (`preview-shots/<id>-v<rev>-<ms>.png`)
    pub verdict_image: Option<String>,
    /// Short live status note while an agent is revising this preview
    pub working_note: Option<String>,
    /// Optional phase badge while revising ("reading", "editing", "verifying", "rendering")
    pub working_step: Option<String>,
    /// Timestamp (ms) when this revision pass began (preserved across consecutive progress calls)
    pub working_since_ms: Option<u64>,
    /// Live AI thinking/reasoning text streamed by an external agent via `preview progress`
    pub working_thought: Option<String>,
    /// Live AI output/patch stream emitted by an external agent via `preview progress`
    pub working_stream: Option<String>,
    /// Full revision/branchline metadata graph for this preview (100% backwards-compatible on load)
    pub revisions: Vec<PreviewRevision>,
    /// Which revision the current verdict applies to (may be any rev in `revisions`)
    pub verdict_rev: Option<u32>,
    /// Revision explicitly approved when `status == PreviewStatus::Approved` (may be any rev in `revisions`)
    pub approved_rev: Option<u32>,
}

impl PreviewRecord {
    pub fn has_rev(&self, rev: u32) -> bool {
        rev > 0 && (self.rev == rev || self.revisions.iter().any(|r| r.rev == rev))
    }

    pub fn revision(&self, rev: u32) -> Option<&PreviewRevision> {
        self.revisions.iter().find(|r| r.rev == rev)
    }

    pub fn to_value(&self, with_source: bool) -> Value {
        let text = |t: &Option<String>| t.as_ref().map_or(Value::Null, s);
        let mut v = vec![
            ("id", s(&self.id)), ("rev", number(self.rev as u64)), ("from", s(&self.from)), ("title", s(&self.title)),
            ("question", s(&self.question)),
            ("size", self.size.map_or(Value::Null, |(w, h)| s(format!("{w}x{h}")))),
            ("created_ms", number(self.created_ms)), ("updated_ms", number(self.updated_ms)),
            ("compile_ok", self.compile_ok.map_or(Value::Null, Value::Bool)),
            ("compile_errors", Value::Arr(self.compile_errors.iter().map(s).collect())),
            ("status", s(self.status.word())), ("verdict_text", text(&self.verdict_text)),
            ("verdict_source", text(&self.verdict_source)), ("verdict_ms", self.verdict_ms.map_or(Value::Null, number)),
        ];
        if let Some(by) = &self.answered_by { v.push(("answered_by", s(by))); }
        if !self.annotations.is_empty() {
            v.push(("annotations", Value::Arr(self.annotations.iter().map(PreviewAnnotation::to_value).collect())));
        }
        if let Some(img) = &self.verdict_image { v.push(("verdict_image", s(img))); }
        if let Some(note) = &self.working_note { v.push(("working_note", s(note))); }
        if let Some(step) = &self.working_step { v.push(("working_step", s(step))); }
        if let Some(since) = self.working_since_ms { v.push(("working_since_ms", number(since))); }
        if let Some(thought) = &self.working_thought { v.push(("working_thought", s(thought))); }
        if let Some(stream) = &self.working_stream { v.push(("working_stream", s(stream))); }
        if !self.revisions.is_empty() {
            v.push(("revisions", Value::Arr(self.revisions.iter().map(PreviewRevision::to_value).collect())));
        }
        if let Some(vr) = self.verdict_rev { v.push(("verdict_rev", number(vr as u64))); }
        if let Some(ar) = self.approved_rev { v.push(("approved_rev", number(ar as u64))); }
        if with_source { v.push(("source", s(&self.source))); }
        obj(v)
    }

    pub fn from_value(v: &Value) -> Option<Self> {
        let text = |key| v.get(key).and_then(Value::as_str).map(str::to_string);
        let ms = |key| v.get(key).and_then(Value::as_u64);
        let annotations = match v.get("annotations") {
            None | Some(Value::Null) => Vec::new(),
            Some(arr) => parse_annotations(arr)?,
        };
        let rev = u32::try_from(ms("rev")?).ok()?;
        let size = match text("size") { Some(size) => Some(parse_size(&size)?), None => None };
        let updated_ms = ms("updated_ms")?;
        let mut revisions = match v.get("revisions") {
            None | Some(Value::Null) => Vec::new(),
            Some(arr) => parse_revisions(arr)?,
        };
        if revisions.is_empty() && rev > 0 {
            revisions.push(PreviewRevision {
                rev,
                parent_rev: None,
                branch: "main".into(),
                label: "Initial".into(),
                prompt: String::new(),
                size: size.map(|(w, h)| [w, h]),
                at_ms: updated_ms,
                source_file: None,
            });
        }
        let opt_u32 = |key: &str| match v.get(key) {
            None | Some(Value::Null) => Some(None),
            Some(val) => Some(Some(u32::try_from(val.as_u64()?).ok()?)),
        };
        let verdict_rev = opt_u32("verdict_rev")?;
        let approved_rev = opt_u32("approved_rev")?;
        Some(Self {
            id: text("id")?,
            rev,
            from: text("from")?,
            title: text("title")?,
            question: text("question")?,
            size,
            source: text("source").unwrap_or_default(),
            created_ms: ms("created_ms")?,
            updated_ms,
            compile_ok: v.get("compile_ok").and_then(Value::as_bool),
            compile_errors: strings(v.get("compile_errors")?)?,
            status: PreviewStatus::from_word(&text("status")?)?,
            verdict_text: text("verdict_text"),
            verdict_source: text("verdict_source"),
            verdict_ms: ms("verdict_ms"),
            answered_by: text("answered_by"),
            annotations,
            verdict_image: text("verdict_image"),
            working_note: text("working_note"),
            working_step: text("working_step"),
            working_since_ms: ms("working_since_ms"),
            working_thought: text("working_thought"),
            working_stream: text("working_stream"),
            revisions,
            verdict_rev,
            approved_rev,
        })
    }

    /// A new revision, or a new preview: nothing is known or decided about it.
    fn unjudged(&mut self) {
        self.compile_ok = None;
        self.compile_errors.clear();
        self.status = PreviewStatus::Pending;
        self.verdict_text = None;
        self.verdict_source = None;
        self.verdict_ms = None;
        self.answered_by = None;
        self.annotations.clear();
        self.verdict_image = None;
        self.working_note = None;
        self.working_step = None;
        self.working_since_ms = None;
        self.working_thought = None;
        self.working_stream = None;
        self.verdict_rev = None;
        self.approved_rev = None;
    }
}

/// `WxH` in layout points, both above zero.
pub fn parse_size(text: &str) -> Option<(u32, u32)> {
    let (w, h) = text.split_once('x')?;
    let side = |t: &str| t.parse::<u32>().ok().filter(|n| *n > 0);
    Some((side(w)?, side(h)?))
}

fn number(n: u64) -> Value { Value::Int(n as i64) }

fn as_f64(v: &Value) -> Option<f64> {
    match v {
        Value::F64(f) if f.is_finite() => Some(*f),
        Value::Int(i) => Some(*i as f64),
        _ => None,
    }
}

fn parse_annotations(v: &Value) -> Option<Vec<PreviewAnnotation>> {
    v.as_arr()?.iter().map(PreviewAnnotation::from_value).collect()
}

fn parse_revisions(v: &Value) -> Option<Vec<PreviewRevision>> {
    v.as_arr()?.iter().map(PreviewRevision::from_value).collect()
}

fn trim_tail_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

fn set_capped_utf8(slot: &mut Option<String>, text: &str, max_bytes: usize) {
    if text.is_empty() {
        *slot = None;
    } else {
        *slot = Some(trim_tail_utf8(text, max_bytes).to_string());
    }
}

fn append_capped_utf8(slot: &mut Option<String>, delta: &str, max_bytes: usize) {
    if delta.is_empty() {
        return;
    }
    let mut buf = slot.take().unwrap_or_default();
    buf.push_str(delta);
    if buf.len() > max_bytes {
        let kept = trim_tail_utf8(&buf, max_bytes).to_string();
        *slot = (!kept.is_empty()).then_some(kept);
    } else {
        *slot = Some(buf);
    }
}

/// Standard base64 decoder with strict output size bound.
fn decode_base64(input: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
    let bytes = input.as_bytes();
    let max_encoded = max_bytes.saturating_div(3).saturating_add(2).saturating_mul(4);
    if bytes.len() > max_encoded {
        return Err(format!("image exceeds {max_bytes} byte limit"));
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    let mut buf = [0u8; 4];
    let mut len = 0usize;
    let mut saw_pad = false;
    for &b in bytes {
        if b.is_ascii_whitespace() {
            continue;
        }
        if saw_pad && b != b'=' {
            return Err("invalid base64 padding".into());
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => {
                saw_pad = true;
                64
            }
            _ => return Err("invalid base64 character".into()),
        };
        buf[len] = val;
        len += 1;
        if len == 4 {
            if buf[0] == 64 || buf[1] == 64 {
                return Err("invalid base64 padding".into());
            }
            out.push((buf[0] << 2) | (buf[1] >> 4));
            if buf[2] != 64 {
                out.push((buf[1] << 4) | (buf[2] >> 2));
                if buf[3] != 64 {
                    out.push((buf[2] << 6) | buf[3]);
                }
            } else if buf[3] != 64 {
                return Err("invalid base64 padding".into());
            }
            if out.len() > max_bytes {
                return Err(format!("image exceeds {max_bytes} byte limit"));
            }
            len = 0;
        }
    }
    if len == 1 {
        return Err("truncated base64 input".into());
    } else if len == 2 {
        if buf[0] == 64 || buf[1] == 64 {
            return Err("invalid base64 padding".into());
        }
        out.push((buf[0] << 2) | (buf[1] >> 4));
    } else if len == 3 {
        if buf[0] == 64 || buf[1] == 64 || buf[2] == 64 {
            return Err("invalid base64 padding".into());
        }
        out.push((buf[0] << 2) | (buf[1] >> 4));
        out.push((buf[1] << 4) | (buf[2] >> 2));
    }
    if out.len() > max_bytes {
        return Err(format!("image exceeds {max_bytes} byte limit"));
    }
    Ok(out)
}

fn strings(v: &Value) -> Option<Vec<String>> {
    v.as_arr()?.iter().map(|v| v.as_str().map(str::to_string)).collect()
}

fn id_number(id: &str) -> u64 { id.strip_prefix('P').and_then(|n| n.parse().ok()).unwrap_or(0) }

#[derive(Default)]
struct St {
    recs: Vec<PreviewRecord>,
    /// Cached `.splash` sources per `(id, rev)` so memory stores and hot checkouts stay instant.
    rev_sources: HashMap<(String, u32), String>,
    /// What `follow` compares: it starts at the time the store was opened, so a restarted master
    /// never answers a revision it gave before.
    rev: u64,
    /// The highest id given, a removed preview's too
    last_id: u64,
}

impl St {
    fn index(&self, v: &Value) -> Result<usize, String> {
        let id = required(v, "id")?;
        self.recs.iter().position(|r| r.id == id).ok_or_else(|| format!("no preview {id}"))
    }

    fn replay(&mut self, v: &Value) {
        match v.get("op").and_then(Value::as_str).unwrap_or("") {
            "meta" => self.last_id = self.last_id.max(v.get("last_id").and_then(Value::as_u64).unwrap_or(0)),
            "p" => {
                let Some(rec) = v.get("p").and_then(PreviewRecord::from_value) else { return };
                self.last_id = self.last_id.max(id_number(&rec.id));
                if !rec.source.is_empty() {
                    self.rev_sources.insert((rec.id.clone(), rec.rev), rec.source.clone());
                }
                match self.recs.iter().position(|old| old.id == rec.id) {
                    Some(i) => self.recs[i] = rec,
                    None => self.recs.push(rec),
                }
            }
            op => {
                let Ok(i) = self.index(v) else { return };
                let rev_val = v.get("rev").and_then(Value::as_u64);
                let at_rev = rev_val == Some(self.recs[i].rev as u64);
                let has_rev = rev_val.and_then(|r| u32::try_from(r).ok()).is_some_and(|r| self.recs[i].has_rev(r));
                match op {
                    "report" if at_rev => report_into(&mut self.recs[i], v),
                    "verdict" if has_rev => verdict_into(&mut self.recs[i], v),
                    "progress" => progress_into(&mut self.recs[i], v),
                    "remove" => {
                        let id = self.recs.remove(i).id;
                        self.rev_sources.retain(|(rid, _), _| rid != &id);
                    }
                    _ => {}
                }
            }
        }
    }
}

fn report_into(rec: &mut PreviewRecord, v: &Value) {
    rec.compile_ok = v.get("ok").and_then(Value::as_bool);
    rec.compile_errors = v.get("errors").and_then(strings).unwrap_or_default();
}

fn progress_into(rec: &mut PreviewRecord, v: &Value) {
    if v.get("clear").and_then(Value::as_bool) == Some(true) {
        rec.working_note = None;
        rec.working_step = None;
        rec.working_since_ms = None;
        rec.working_thought = None;
        rec.working_stream = None;
        return;
    }
    if let Some(note_val) = v.get("note") {
        rec.working_note = note_val.as_str().map(str::trim).filter(|t| !t.is_empty()).map(str::to_string);
    }
    if let Some(step_val) = v.get("step") {
        rec.working_step = step_val.as_str().map(str::trim).filter(|t| !t.is_empty()).map(str::to_string);
    }
    if let Some(since) = v.get("since_ms").and_then(Value::as_u64) {
        rec.working_since_ms = Some(since);
    }
    if let Some(thought) = v.get("thought").and_then(Value::as_str) {
        set_capped_utf8(&mut rec.working_thought, thought, MAX_WORKING_STREAM_BYTES);
    }
    if let Some(delta) = v.get("thought_delta").and_then(Value::as_str) {
        append_capped_utf8(&mut rec.working_thought, delta, MAX_WORKING_STREAM_BYTES);
    }
    if let Some(stream) = v.get("stream").and_then(Value::as_str) {
        set_capped_utf8(&mut rec.working_stream, stream, MAX_WORKING_STREAM_BYTES);
    }
    if let Some(delta) = v.get("stream_delta").and_then(Value::as_str) {
        append_capped_utf8(&mut rec.working_stream, delta, MAX_WORKING_STREAM_BYTES);
    }
}

fn verdict_into(rec: &mut PreviewRecord, v: &Value) {
    let text = |key| v.get(key).and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_string);
    let Some(status) = text("status").and_then(|w| PreviewStatus::from_word(&w)) else { return };
    let rev = v.get("rev").and_then(Value::as_u64).and_then(|r| u32::try_from(r).ok()).unwrap_or(rec.rev);
    rec.status = status;
    rec.verdict_rev = Some(rev);
    rec.approved_rev = (status == PreviewStatus::Approved).then_some(rev);
    rec.verdict_text = text("text");
    rec.verdict_source = text("source");
    rec.verdict_ms = v.get("at_ms").and_then(Value::as_u64);
    rec.answered_by = text("answered_by");
    rec.annotations = v.get("annotations").and_then(parse_annotations).unwrap_or_default();
    rec.verdict_image = text("verdict_image");
    rec.working_note = None;
    rec.working_step = None;
    rec.working_since_ms = None;
    rec.working_thought = None;
    rec.working_stream = None;
}

pub struct Previews {
    path: Option<PathBuf>,
    machine: String,
    publish: Option<Publish>,
    st: Mutex<St>,
    changed: Condvar,
}

impl Previews {
    pub fn memory() -> Arc<Self> {
        Arc::new(Self { path: None, machine: String::new(), publish: None, st: Mutex::new(St { rev: 1, ..St::default() }), changed: Condvar::new() })
    }

    /// The store at `path`. One that cannot be read stays as it is (nothing is compacted over it):
    /// the master runs on without its previews and says so.
    pub fn open(path: PathBuf, machine: &str, publish: Publish) -> Arc<Self> {
        let (bytes, readable) = match std::fs::read(&path) {
            Ok(bytes) => (bytes, true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Vec::new(), true),
            Err(e) => {
                eprintln!("devhub: cannot read previews at {}: {e}", path.display());
                (Vec::new(), false)
            }
        };
        let mut st = St { rev: wall_ms().max(1), ..St::default() };
        for line in bytes.split(|b| *b == b'\n') {
            if let Ok(v) = parse(line) { st.replay(&v); }
        }
        let previews = Arc::new(Self { path: Some(path), machine: machine.into(), publish: Some(publish), st: Mutex::new(st), changed: Condvar::new() });
        if readable {
            if let Err(e) = previews.compact() { eprintln!("devhub: cannot compact previews: {e}"); }
        }
        previews
    }

    /// The store as one line per preview, after the highest id given.
    fn compact(&self) -> std::io::Result<()> {
        let st = self.st.lock().unwrap();
        let Some(path) = &self.path else { return Ok(()) };
        if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) { std::fs::create_dir_all(dir)?; }
        let tmp = path.with_extension("jsonl.new");
        let mut f = std::fs::File::create(&tmp)?;
        writeln!(f, "{}", obj(vec![("op", s("meta")), ("last_id", number(st.last_id))]).to_json())?;
        for rec in &st.recs {
            writeln!(f, "{}", obj(vec![("op", s("p")), ("p", rec.to_value(true))]).to_json())?;
        }
        f.sync_data()?;
        std::fs::rename(tmp, path)
    }

    fn write_line(path: &std::path::Path, v: &Value) -> std::io::Result<()> {
        if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) { std::fs::create_dir_all(dir)?; }
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
        writeln!(f, "{}", v.to_json())?;
        f.sync_data()
    }

    fn save_verdict_png(&self, id: &str, rev: u64, at_ms: u64, png: &[u8]) -> Result<Option<String>, String> {
        let Some(store_path) = &self.path else { return Ok(None) };
        let base = store_path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| std::path::Path::new("."));
        let dir = base.join("preview-shots");
        std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create preview-shots dir {}: {e}", dir.display()))?;
        let name = format!("{id}-v{rev}-{at_ms}.png");
        let dest = dir.join(&name);
        let tmp = dir.join(format!("{name}.tmp"));
        let mut f = std::fs::File::create(&tmp).map_err(|e| format!("cannot write annotated screenshot: {e}"))?;
        f.write_all(png).map_err(|e| format!("cannot write annotated screenshot: {e}"))?;
        f.sync_data().map_err(|e| format!("cannot sync annotated screenshot: {e}"))?;
        drop(f);
        std::fs::rename(&tmp, &dest).map_err(|e| format!("cannot save annotated screenshot: {e}"))?;
        Ok(Some(dest.to_string_lossy().into_owned()))
    }

    fn save_rev_source(&self, id: &str, rev: u32, source: &str) -> Result<Option<String>, String> {
        let Some(store_path) = &self.path else { return Ok(None) };
        let base = store_path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| std::path::Path::new("."));
        let dir = base.join("preview-revs");
        std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create preview-revs dir {}: {e}", dir.display()))?;
        let name = format!("{id}-v{rev}.splash");
        let dest = dir.join(&name);
        let tmp = dir.join(format!("{name}.tmp"));
        let mut f = std::fs::File::create(&tmp).map_err(|e| format!("cannot write preview revision: {e}"))?;
        f.write_all(source.as_bytes()).map_err(|e| format!("cannot write preview revision: {e}"))?;
        f.sync_data().map_err(|e| format!("cannot sync preview revision: {e}"))?;
        drop(f);
        std::fs::rename(&tmp, &dest).map_err(|e| format!("cannot save preview revision: {e}"))?;
        Ok(Some(dest.to_string_lossy().into_owned()))
    }

    fn load_rev_source(&self, st: &St, rec: &PreviewRecord, rev: u32) -> Result<String, String> {
        if let Some(src) = st.rev_sources.get(&(rec.id.clone(), rev)) {
            return Ok(src.clone());
        }
        if rev == rec.rev && !rec.source.is_empty() {
            return Ok(rec.source.clone());
        }
        if let Some(sf) = rec.revision(rev).and_then(|r| r.source_file.as_deref()) {
            if let Ok(src) = std::fs::read_to_string(sf) {
                return Ok(src);
            }
        }
        if let Some(store_path) = &self.path {
            let base = store_path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| std::path::Path::new("."));
            let candidate = base.join("preview-revs").join(format!("{}-v{rev}.splash", rec.id));
            if let Ok(src) = std::fs::read_to_string(&candidate) {
                return Ok(src);
            }
        }
        Err(format!("source for {} rev {rev} is not stored", rec.id))
    }

    fn append(&self, v: Value) -> Result<(), String> {
        let Some(path) = &self.path else { return Ok(()) };
        Self::write_line(path, &v).map_err(|e| format!("cannot save previews: {e}"))
    }

    fn changed(&self, st: &mut St) {
        st.rev += 1;
        self.changed.notify_all();
    }

    fn publish(&self, sev: Sev, line: String) {
        if let Some(publish) = &self.publish { publish(hub_record(&self.machine, "", 0, "preview", sev, line, String::new())); }
    }

    /// One request line, `<verb> {json}`; `judge` names who asks (a verdict's alone).
    pub fn serve(&self, line: &str, judge: &dyn Fn() -> Judged, out: &mut Vec<String>) {
        if let Err(e) = self.request(line, judge, out) { out.push(format!("{{\"err\":{}}}", json_str(&e))); }
    }

    fn request(&self, line: &str, judge: &dyn Fn() -> Judged, out: &mut Vec<String>) -> Result<(), String> {
        let (verb, body) = line.trim().split_once(' ').ok_or("expected a verb and a JSON object")?;
        let v = parse(body.trim().as_bytes()).map_err(|e| format!("invalid JSON: {e}"))?;
        if !matches!(v, Value::Obj(_)) { return Err("expected a JSON object".into()); }
        let mut st = self.st.lock().unwrap();
        match verb {
            "add" => {
                let n = st.last_id.checked_add(1).ok_or("preview id overflow")?;
                let now = wall_ms();
                let id = format!("P{n}");
                let source = required(&v, "source")?;
                let size = size_field(&v)?;
                let branch = text_field(&v, "branch")?.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).unwrap_or_else(|| "main".into());
                let label = text_field(&v, "label")?.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).unwrap_or_else(|| "Initial".into());
                let prompt = text_field(&v, "prompt")?.unwrap_or_default();
                let source_file = self.save_rev_source(&id, 1, &source)?;
                let mut rec = PreviewRecord {
                    id: id.clone(), rev: 1, from: required(&v, "from")?, title: required(&v, "title")?,
                    question: text_field(&v, "question")?.unwrap_or_else(|| DEFAULT_QUESTION.into()),
                    size, source: source.clone(), created_ms: now, updated_ms: now,
                    revisions: vec![PreviewRevision {
                        rev: 1,
                        parent_rev: None,
                        branch,
                        label,
                        prompt,
                        size: size.map(|(w, h)| [w, h]),
                        at_ms: now,
                        source_file,
                    }],
                    ..PreviewRecord::default()
                };
                rec.unjudged();
                self.append(obj(vec![("op", s("p")), ("p", rec.to_value(true))]))?;
                let line = format!("preview: {} from {}: {}", rec.id, rec.from, rec.title);
                out.push(obj(vec![("id", s(&rec.id)), ("rev", number(1))]).to_json());
                st.last_id = n;
                st.rev_sources.insert((id, 1), source);
                st.recs.push(rec);
                self.changed(&mut st);
                drop(st);
                self.publish(Sev::Info, line);
            }
            "update" => {
                let i = st.index(&v)?;
                let mut rec = st.recs[i].clone();
                let prev_rev = rec.rev;
                let prev_source = rec.source.clone();
                let prev_size = rec.size;
                let parent_rev = match v.get("parent_rev") {
                    None | Some(Value::Null) => Some(prev_rev),
                    Some(val) => {
                        let p = u32::try_from(val.as_u64().ok_or("parent_rev must be a non-negative integer")?)
                            .ok()
                            .filter(|&r| rec.has_rev(r))
                            .ok_or_else(|| format!("{} has no parent_rev {}", rec.id, val.to_json()))?;
                        Some(p)
                    }
                };
                let default_branch = parent_rev
                    .and_then(|p| rec.revision(p))
                    .map(|r| r.branch.clone())
                    .filter(|b| !b.is_empty())
                    .unwrap_or_else(|| "main".into());
                let branch = text_field(&v, "branch")?
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
                    .unwrap_or(default_branch);
                let label = text_field(&v, "label")?.map(|t| t.trim().to_string()).unwrap_or_default();
                let prompt = text_field(&v, "prompt")?.map(|t| t.trim().to_string()).unwrap_or_default();
                let new_source = required(&v, "source")?;
                // Preserve the prior revision's source on disk if a legacy record didn't have one stored yet.
                if rec.revisions.is_empty() && prev_rev > 0 {
                    let prev_sf = self.save_rev_source(&rec.id, prev_rev, &prev_source)?;
                    rec.revisions.push(PreviewRevision {
                        rev: prev_rev,
                        parent_rev: None,
                        branch: "main".into(),
                        label: "Initial".into(),
                        prompt: String::new(),
                        size: prev_size.map(|(w, h)| [w, h]),
                        at_ms: rec.updated_ms,
                        source_file: prev_sf,
                    });
                } else if let Some(prev_entry) = rec.revisions.iter_mut().find(|r| r.rev == prev_rev) {
                    if prev_entry.source_file.is_none() && !prev_source.is_empty() {
                        prev_entry.source_file = self.save_rev_source(&rec.id, prev_rev, &prev_source)?;
                    }
                }
                rec.source = new_source.clone();
                if let Some(title) = text_field(&v, "title")? { rec.title = title; }
                if let Some(question) = text_field(&v, "question")? { rec.question = question; }
                if let Some(size) = size_field(&v)? { rec.size = Some(size); }
                rec.rev = rec.rev.checked_add(1).ok_or("preview revision overflow")?;
                rec.updated_ms = wall_ms();
                let source_file = self.save_rev_source(&rec.id, rec.rev, &new_source)?;
                rec.revisions.push(PreviewRevision {
                    rev: rec.rev,
                    parent_rev,
                    branch: branch.clone(),
                    label,
                    prompt,
                    size: rec.size.map(|(w, h)| [w, h]),
                    at_ms: rec.updated_ms,
                    source_file,
                });
                rec.unjudged();
                self.append(obj(vec![("op", s("p")), ("p", rec.to_value(true))]))?;
                let line = format!("preview: {} rev {} ({branch}) from {}: {}", rec.id, rec.rev, rec.from, rec.title);
                out.push(obj(vec![("id", s(&rec.id)), ("rev", number(rec.rev as u64)), ("branch", s(&branch))]).to_json());
                st.rev_sources.insert((rec.id.clone(), prev_rev), prev_source);
                st.rev_sources.insert((rec.id.clone(), rec.rev), new_source);
                st.recs[i] = rec;
                self.changed(&mut st);
                drop(st);
                self.publish(Sev::Info, line);
            }
            "rev_source" => {
                let i = st.index(&v)?;
                let rev = u32::try_from(v.get("rev").and_then(Value::as_u64).ok_or("rev must be a non-negative integer")?)
                    .ok()
                    .filter(|&r| st.recs[i].has_rev(r))
                    .ok_or_else(|| format!("{} has no rev {}", st.recs[i].id, v.get("rev").map_or_else(String::new, Value::to_json)))?;
                let source = self.load_rev_source(&st, &st.recs[i], rev)?;
                out.push(obj(vec![("id", s(&st.recs[i].id)), ("rev", number(rev as u64)), ("source", s(&source))]).to_json());
            }
            "list" => {
                let with_source = match v.get("with_source") { None => false, Some(v) => v.as_bool().ok_or("with_source must be a boolean")? };
                out.extend(st.recs.iter().rev().map(|r| r.to_value(with_source).to_json()));
            }
            "show" => {
                let i = st.index(&v)?;
                out.push(st.recs[i].to_value(true).to_json());
            }
            "remove" => {
                let i = st.index(&v)?;
                let rec = st.recs[i].clone();
                // (kept beside the store before it leaves it)
                if let Some(path) = &self.path {
                    let archive = path.with_file_name("preview-archive.jsonl");
                    let line = obj(vec![("op", s("p")), ("p", rec.to_value(true)), ("removed_ms", number(wall_ms()))]);
                    Self::write_line(&archive, &line).map_err(|e| format!("cannot archive the preview at {}: {e}", archive.display()))?;
                }
                self.append(obj(vec![("op", s("remove")), ("id", s(&rec.id))]))?;
                st.recs.remove(i);
                self.changed(&mut st);
                out.push("{\"ok\":true}".into());
                drop(st);
                self.publish(Sev::Info, format!("preview: {} removed", rec.id));
            }
            "report" => {
                let i = st.index(&v)?;
                let rev = v.get("rev").and_then(Value::as_u64).ok_or("rev must be a non-negative integer")?;
                let ok = v.get("ok").and_then(Value::as_bool).ok_or("ok must be true or false")?;
                let errors = match v.get("errors") { None => Vec::new(), Some(e) => strings(e).ok_or("errors must be strings")? };
                // (an older revision's report says nothing about the one that is there now)
                let stale = rev != st.recs[i].rev as u64;
                let news = !stale && (st.recs[i].compile_ok != Some(ok) || st.recs[i].compile_errors != errors);
                if news {
                    let op = obj(vec![("op", s("report")), ("id", s(&st.recs[i].id)), ("rev", number(rev)), ("ok", Value::Bool(ok)),
                        ("errors", Value::Arr(errors.iter().map(s).collect()))]);
                    self.append(op.clone())?;
                    report_into(&mut st.recs[i], &op);
                    self.changed(&mut st);
                }
                out.push(obj(vec![("ok", Value::Bool(true)), ("stale", Value::Bool(stale))]).to_json());
                if news && !ok {
                    let line = format!("preview: {} rev {rev} has errors: {}", st.recs[i].id, errors.first().map_or("", String::as_str));
                    drop(st);
                    self.publish(Sev::Warn, line);
                }
            }
            "verdict" => {
                let i = st.index(&v)?;
                let id = st.recs[i].id.clone();
                let judged = judge();
                let answered_by = crate::askpeer::answered_by(judged.source, v.get("answered_by").and_then(Value::as_str));
                let source = match judged.source {
                    Source::Tray => "aires",
                    Source::Cli => "cli",
                    // Design preview verdicts are interactive UI feedback; when the
                    // user runs Town/aires under an agent-owned JIT, record `"jit"`
                    // instead of refusing their clicks (ask/intake stay gated).
                    Source::Refused => "jit",
                };
                let status = required(&v, "status")?;
                let status = PreviewStatus::from_word(&status).filter(|s| *s != PreviewStatus::Pending).ok_or("status is approved, rejected or feedback")?;
                let text = text_field(&v, "text")?.unwrap_or_default();
                let annotations = match v.get("annotations") {
                    None | Some(Value::Null) => Vec::new(),
                    Some(arr) => {
                        let parsed = parse_annotations(arr).ok_or("annotations must be an array of annotation objects")?;
                        if parsed.len() > MAX_ANNOTATIONS {
                            return Err(format!("too many annotations (max {MAX_ANNOTATIONS})"));
                        }
                        parsed
                    }
                };
                let png_bytes = match v.get("image_png_b64") {
                    None | Some(Value::Null) => None,
                    Some(val) => {
                        let b64 = val.as_str().ok_or("image_png_b64 must be a base64 string")?;
                        if b64.is_empty() {
                            None
                        } else {
                            let bytes = decode_base64(b64, MAX_VERDICT_PNG_BYTES)?;
                            if !bytes.starts_with(PNG_MAGIC) {
                                return Err("image_png_b64 must be a valid PNG image".into());
                            }
                            Some(bytes)
                        }
                    }
                };
                if status == PreviewStatus::Feedback && text.trim().is_empty() && annotations.is_empty() {
                    return Err("feedback needs its text or annotations".into());
                }
                let rev = v.get("rev").and_then(Value::as_u64).ok_or("rev must be a non-negative integer")?;
                let rev_u32 = u32::try_from(rev).ok().filter(|&r| st.recs[i].has_rev(r)).ok_or_else(|| {
                    format!("{id} has no rev {rev} (latest is rev {}): look at it again", st.recs[i].rev)
                })?;
                let at_ms = wall_ms();
                let verdict_image = match png_bytes {
                    Some(bytes) => self.save_verdict_png(&id, rev, at_ms, &bytes)?,
                    None => None,
                };
                let mut fields = vec![("op", s("verdict")), ("id", s(&id)), ("rev", number(rev_u32 as u64)), ("status", s(status.word())), ("text", s(text.trim())),
                    ("source", s(source)), ("at_ms", number(at_ms))];
                if let Some(by) = &answered_by { fields.push(("answered_by", s(by))); }
                if !annotations.is_empty() {
                    fields.push(("annotations", Value::Arr(annotations.iter().map(PreviewAnnotation::to_value).collect())));
                }
                if let Some(img) = &verdict_image { fields.push(("verdict_image", s(img))); }
                let op = obj(fields);
                self.append(op.clone())?;
                verdict_into(&mut st.recs[i], &op);
                self.changed(&mut st);
                out.push("{\"ok\":true}".into());
                drop(st);
                let by = answered_by.map_or(String::new(), |by| format!(", answered by {by}"));
                self.publish(Sev::Info, format!("preview: {id} rev {rev_u32}: the user's verdict, {} ({source}){by}", status.word()));
            }
            "wait" => {
                let id = required(&v, "id")?;
                let since = v.get("since_rev").and_then(Value::as_u64).unwrap_or(0);
                let deadline = v.get("timeout_ms").and_then(Value::as_u64).map(|ms| Instant::now() + Duration::from_millis(ms));
                st.index(&v)?;
                loop {
                    if makepad_remote::lines::client_gone() { return Ok(()); }
                    let rec = st.recs.iter().find(|r| r.id == id).ok_or_else(|| format!("{id} was removed before a verdict"))?;
                    if (rec.status != PreviewStatus::Pending || rec.compile_ok == Some(false)) && rec.rev as u64 >= since {
                        out.push(rec.to_value(false).to_json());
                        return Ok(());
                    }
                    let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
                    if left == Some(Duration::ZERO) { return Err(format!("no verdict on {id} yet: the wait timed out")); }
                    st = self.changed.wait_timeout(st, left.map_or(RECHECK, |l| l.min(RECHECK))).unwrap().0;
                }
            }
            "progress" => {
                let i = st.index(&v)?;
                let id = st.recs[i].id.clone();
                let clear = match v.get("clear") {
                    None => false,
                    Some(val) => val.as_bool().ok_or("clear must be a boolean")?,
                };
                if clear {
                    let had = st.recs[i].working_note.is_some()
                        || st.recs[i].working_step.is_some()
                        || st.recs[i].working_since_ms.is_some()
                        || st.recs[i].working_thought.is_some()
                        || st.recs[i].working_stream.is_some();
                    if had {
                        let op = obj(vec![("op", s("progress")), ("id", s(&id)), ("clear", Value::Bool(true))]);
                        self.append(op.clone())?;
                        progress_into(&mut st.recs[i], &op);
                        self.changed(&mut st);
                    }
                    out.push("{\"ok\":true}".into());
                } else {
                    let opt_raw = |key: &str| -> Result<Option<String>, String> {
                        match v.get(key) {
                            None | Some(Value::Null) => Ok(None),
                            Some(val) => val.as_str().map(|t| Some(t.to_string())).ok_or_else(|| format!("{key} must be text")),
                        }
                    };
                    let note = text_field(&v, "note")?.map(|t| t.trim().to_string());
                    let step = text_field(&v, "step")?.map(|t| t.trim().to_string());
                    let thought = opt_raw("thought")?;
                    let thought_delta = opt_raw("thought_delta")?;
                    let stream = opt_raw("stream")?;
                    let stream_delta = opt_raw("stream_delta")?;
                    if note.is_none()
                        && thought.is_none()
                        && thought_delta.is_none()
                        && stream.is_none()
                        && stream_delta.is_none()
                    {
                        return Err("progress needs note, thought, thought_delta, stream, stream_delta or clear".into());
                    }
                    let since_ms = st.recs[i].working_since_ms.unwrap_or_else(wall_ms);
                    let mut fields = vec![
                        ("op", s("progress")),
                        ("id", s(&id)),
                        ("since_ms", number(since_ms)),
                    ];
                    if let Some(n) = &note { fields.push(("note", s(n))); }
                    if let Some(st_val) = &step { fields.push(("step", s(st_val))); }
                    if let Some(t) = &thought { fields.push(("thought", s(trim_tail_utf8(t, MAX_WORKING_STREAM_BYTES)))); }
                    if let Some(td) = &thought_delta { fields.push(("thought_delta", s(trim_tail_utf8(td, MAX_WORKING_STREAM_BYTES)))); }
                    if let Some(sr) = &stream { fields.push(("stream", s(trim_tail_utf8(sr, MAX_WORKING_STREAM_BYTES)))); }
                    if let Some(sd) = &stream_delta { fields.push(("stream_delta", s(trim_tail_utf8(sd, MAX_WORKING_STREAM_BYTES)))); }
                    let op = obj(fields);
                    self.append(op.clone())?;
                    progress_into(&mut st.recs[i], &op);
                    self.changed(&mut st);
                    out.push(obj(vec![("ok", Value::Bool(true)), ("since_ms", number(since_ms))]).to_json());
                    if let Some(n) = note {
                        let tag = step.as_deref().map_or(String::new(), |t| format!(" [{t}]"));
                        drop(st);
                        self.publish(Sev::Info, format!("preview: {id} working{tag}: {n}"));
                    }
                }
            }
            "follow" => {
                let rev = v.get("rev").and_then(Value::as_u64).ok_or("rev must be a non-negative integer")?;
                loop {
                    if makepad_remote::lines::client_gone() { return Ok(()); }
                    // any other revision (also one from before a restart) gets the whole list,
                    // newest first, without the sources
                    if rev == 0 || st.rev != rev {
                        out.push(obj(vec![("rev", number(st.rev))]).to_json());
                        out.extend(st.recs.iter().rev().map(|r| r.to_value(false).to_json()));
                        return Ok(());
                    }
                    st = self.changed.wait_timeout(st, RECHECK).unwrap().0;
                }
            }
            _ => return Err("preview add | update | progress | rev_source | list | show | wait | remove | follow | report | verdict".into()),
        }
        Ok(())
    }
}

/// How long a `wait` or `follow` sleeps before it looks again unwoken: whether its client is
/// gone. A change wakes it at once ([`Previews::changed`]).
const RECHECK: Duration = Duration::from_secs(60);

fn required(v: &Value, key: &str) -> Result<String, String> {
    v.get(key).and_then(Value::as_str).filter(|t| !t.trim().is_empty()).map(str::to_string).ok_or_else(|| format!("{key} is required"))
}

/// An optional text: None when absent or blank.
fn text_field(v: &Value, key: &str) -> Result<Option<String>, String> {
    match v.get(key) {
        None => Ok(None),
        Some(v) => v.as_str().map(|t| (!t.trim().is_empty()).then(|| t.to_string())).ok_or_else(|| format!("{key} must be text")),
    }
}

fn size_field(v: &Value) -> Result<Option<(u32, u32)>, String> {
    text_field(v, "size")?.map(|t| parse_size(&t).ok_or_else(|| format!("size is <width>x<height> in layout points, not {t:?}"))).transpose()
}

pub fn register(ep: &makepad_remote::endpoint::Endpoint, previews: Arc<Previews>) {
    ep.register("preview", 1, makepad_remote::lines::service("preview", Arc::new(move |line, out| {
        let pid = makepad_remote::lines::asked_on().map_or(0, |c| c.peer().pid);
        previews.serve(line, &|| crate::askpeer::judge(pid), out);
    })));
}

pub const HELP: &str = "  preview add --from <who> --title <t> [--question <q>] [--size WxH] [--branch <b>] [--label <l>] <file.splash>
                                          show the user a design before it is built: aires/Town renders the
                                          Splash body (sent inline) in a sandbox, no network or files,
                                          and asks Approve or Request changes (prints the id, P<n>)
  preview update <id> [--title <t>] [--question <q>] [--size WxH] [--parent <rev>] [--branch <b>] [--label <l>] [--prompt <p>] <file.splash>
                                          a new revision/branch of it: its verdict and progress start over
  preview rev-source <id> <rev> [--json]  print the stored .splash source for a historical revision
  preview progress <id> [--note <text>] [--step <phase>] [--thought <t> | --thought-delta <c>] [--stream <t> | --stream-delta <c>] | --clear
                                          stream live AI revision progress & thinking/code deltas to Town/aires (auto-clears on update)
  preview list [--json]                   previews, the newest first
  preview show <id> [--json]              its question, revisions, whether it compiled, its errors and verdict
  preview wait <id> [--timeout <s>] [--json]
                                          wait for the user's verdict (or wake at once on a compile/runtime error)
  preview remove <id>                     take it from the list (kept beside the store)
                                          a verdict is the user's alone, given in Town/aires";

/// The request line of a `preview` command, and whether it prints JSON. Files are read here, so a
/// sandboxed caller's path never has to be readable by the master or aires.
fn cli_request(a: &[&str], read: &dyn Fn(&str) -> Result<String, String>) -> Result<(String, bool), String> {
    let usage = || format!("usage:\n{HELP}");
    let (verb, rest) = a.split_first().ok_or_else(usage)?;
    let (mut words, mut fields, mut json, mut clear, mut timeout, mut parent_rev) =
        (Vec::new(), Vec::new(), false, false, None, None);
    let mut i = 0;
    while i < rest.len() {
        let key = match rest[i] {
            "--from" if *verb == "add" => "from",
            "--title" if matches!(*verb, "add" | "update") => "title",
            "--question" if matches!(*verb, "add" | "update") => "question",
            "--size" if matches!(*verb, "add" | "update") => "size",
            "--branch" if matches!(*verb, "add" | "update") => "branch",
            "--label" if matches!(*verb, "add" | "update") => "label",
            "--prompt" if matches!(*verb, "add" | "update") => "prompt",
            "--parent" | "--parent-rev" if *verb == "update" => "parent_rev",
            "--note" if *verb == "progress" => "note",
            "--step" if *verb == "progress" => "step",
            "--thought" if *verb == "progress" => "thought",
            "--thought-delta" if *verb == "progress" => "thought_delta",
            "--stream" if *verb == "progress" => "stream",
            "--stream-delta" if *verb == "progress" => "stream_delta",
            "--clear" if *verb == "progress" => {
                clear = true;
                i += 1;
                continue;
            }
            "--timeout" if *verb == "wait" => "timeout",
            "--json" if matches!(*verb, "list" | "show" | "wait" | "rev-source") => {
                json = true;
                i += 1;
                continue;
            }
            word if word.starts_with('-') => return Err(format!("unknown {verb} argument {word}")),
            word => {
                words.push(word);
                i += 1;
                continue;
            }
        };
        let value = *rest.get(i + 1).filter(|v| !v.starts_with("--")).ok_or_else(|| format!("{} needs a value", rest[i]))?;
        if key == "timeout" {
            timeout = Some(value.parse::<u64>().ok().and_then(|s| s.checked_mul(1000)).ok_or("--timeout is in whole seconds")?);
        } else if key == "parent_rev" {
            if parent_rev.is_some() { return Err("parent_rev was given twice".into()); }
            let n = value.parse::<u32>().ok().filter(|&n| n > 0).ok_or("--parent must be a positive revision number")?;
            parent_rev = Some(n);
        } else {
            if fields.iter().any(|(k, _)| *k == key) { return Err(format!("{key} was given twice")); }
            fields.push((key, s(value)));
        }
        i += 2;
    }
    let wire_verb = match (*verb, words.as_slice()) {
        ("add", [file]) => {
            for key in ["from", "title"] {
                if !fields.iter().any(|(k, _)| *k == key) { return Err(format!("add needs --{key}")); }
            }
            fields.push(("source", s(read(file)?)));
            "add"
        }
        ("update", [id, file]) => {
            fields.push(("id", s(*id)));
            fields.push(("source", s(read(file)?)));
            if let Some(p) = parent_rev { fields.push(("parent_rev", number(p as u64))); }
            "update"
        }
        ("rev-source", [id, rev_str]) => {
            let rev = rev_str.parse::<u32>().ok().filter(|&n| n > 0).ok_or("rev must be a positive integer")?;
            fields.push(("id", s(*id)));
            fields.push(("rev", number(rev as u64)));
            "rev_source"
        }
        ("progress", [id]) => {
            fields.push(("id", s(*id)));
            let has_payload = fields.iter().any(|(k, _)| matches!(*k, "note" | "thought" | "thought_delta" | "stream" | "stream_delta"));
            let has_any = has_payload || fields.iter().any(|(k, _)| *k == "step");
            if clear {
                if has_any {
                    return Err("progress --clear cannot be combined with --note, --step, --thought or --stream".into());
                }
                fields.push(("clear", Value::Bool(true)));
            } else if !has_payload {
                return Err("progress needs --note, --thought, --thought-delta, --stream, --stream-delta or --clear".into());
            }
            "progress"
        }
        ("list", []) => "list",
        ("show" | "wait" | "remove", [id]) => {
            fields.push(("id", s(*id)));
            if let Some(ms) = timeout { fields.push(("timeout_ms", number(ms))); }
            *verb
        }
        _ => return Err(usage()),
    };
    Ok((format!("{wire_verb} {}", obj(fields).to_json()), json))
}

fn format_annotation(a: &PreviewAnnotation) -> String {
    let rect = format!(
        "[{},{} {}x{}]",
        a.x.round() as i64,
        a.y.round() as i64,
        a.w.round() as i64,
        a.h.round() as i64,
    );
    let target = match (a.widget_path.is_empty(), a.widget_text.is_empty()) {
        (false, false) => format!(" ({} | {})", a.widget_path, json_str(&a.widget_text)),
        (false, true) => format!(" ({})", a.widget_path),
        (true, false) => format!(" ({})", json_str(&a.widget_text)),
        (true, true) => String::new(),
    };
    let comment = a.comment.trim();
    if comment.is_empty() {
        format!("#{} {rect}{target}", a.num)
    } else {
        format!("#{} {rect}{target}: {comment}", a.num)
    }
}

fn push_annotation_lines(out: &mut String, r: &PreviewRecord) {
    use std::fmt::Write;
    if !r.annotations.is_empty() {
        out.push_str("annotations:\n");
        for a in &r.annotations {
            let _ = writeln!(out, "  {}", format_annotation(a));
        }
    }
    if let Some(img) = &r.verdict_image {
        let _ = writeln!(out, "verdict_image: {img}");
    }
}

/// A preview as `show` prints it.
fn card(r: &PreviewRecord) -> String {
    use std::fmt::Write;
    let mut out = format!("{} rev {} [{}] from {}: {}\n", r.id, r.rev, r.status.word(), r.from, r.title);
    let _ = writeln!(out, "question: {}", r.question);
    if let Some((w, h)) = r.size { let _ = writeln!(out, "size: {w}x{h}"); }
    let _ = writeln!(out, "source: {} bytes", r.source.len());
    if r.revisions.len() > 1 {
        let mut branches = Vec::new();
        for rev in &r.revisions {
            if !branches.iter().any(|b: &String| b == &rev.branch) {
                branches.push(rev.branch.clone());
            }
        }
        let _ = writeln!(out, "revisions: {} (branches: {})", r.revisions.len(), branches.join(", "));
    }
    match r.compile_ok {
        None => out.push_str("compile: not yet evaluated (aires evaluates it when the user opens it)\n"),
        Some(true) => out.push_str("compile: ok\n"),
        Some(false) => {
            out.push_str("compile: failed\n");
            for e in &r.compile_errors { let _ = writeln!(out, "  {e}"); }
        }
    }
    if r.status != PreviewStatus::Pending {
        let _ = writeln!(out, "verdict: {}", verdict_words(r));
        if let Some(vr) = r.verdict_rev {
            let branch = r.revision(vr).map(|rev| rev.branch.as_str()).unwrap_or("main");
            let note = if vr != r.rev { format!(" (head is rev {})", r.rev) } else { String::new() };
            let _ = writeln!(out, "verdict_rev: v{vr} ({branch}){note}");
        }
    }
    if r.working_note.is_some() || r.working_thought.is_some() || r.working_stream.is_some() {
        let step = r.working_step.as_deref().map_or(String::new(), |t| format!("[{t}] "));
        let note = r.working_note.as_deref().unwrap_or("streaming");
        let _ = writeln!(out, "working: {step}{note}");
    }
    push_annotation_lines(&mut out, r);
    out
}

/// What `preview wait` prints when woken by a verdict or a compile/runtime failure.
fn wait_output(r: &PreviewRecord) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    if r.status == PreviewStatus::Pending && r.compile_ok == Some(false) {
        let _ = writeln!(out, "{} rev {} compile: failed", r.id, r.rev);
        for e in &r.compile_errors {
            let _ = writeln!(out, "  {e}");
        }
        return out;
    }
    let vrev = r.verdict_rev.unwrap_or(r.rev);
    let branch = r.revision(vrev).map(|rev| rev.branch.as_str()).unwrap_or("main");
    let _ = writeln!(out, "{} rev {} {}", r.id, vrev, verdict_words(r));
    if r.revisions.len() > 1 || vrev != r.rev || branch != "main" {
        let _ = writeln!(out, "verdict_rev: v{vrev} (branch={branch}, head=v{})", r.rev);
    }
    push_annotation_lines(&mut out, r);
    out
}

fn verdict_words(r: &PreviewRecord) -> String {
    let text = r.verdict_text.as_ref().map_or(String::new(), |t| format!(": {t}"));
    let by = r.answered_by.as_ref().map_or(String::new(), |by| format!(", answered_by={}", json_str(by)));
    format!("{} (source={}{by}){text}", r.status.word(), r.verdict_source.as_deref().unwrap_or("?"))
}

pub fn cli(a: &[&str]) -> i32 {
    let read = |path: &str| std::fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"));
    let (line, json) = match cli_request(a, &read) {
        Ok(r) => r,
        Err(e) => { eprintln!("makepad devhub preview: {e}"); return 2; }
    };
    let call = || {
        let c = makepad_devhub_client::ask::control()?;
        makepad_devhub_client::ask::ask(&c, None, "preview", &line)
    };
    let result = if a.first() == Some(&"wait") { makepad_devhub_client::ask::retry_master(call) } else { call() };
    let lines = match result {
        Ok(lines) => lines,
        Err(e) => { eprintln!("makepad devhub preview: {e}"); return 2; }
    };
    let mut code = 0;
    for line in lines {
        let v = match parse(line.as_bytes()) {
            Ok(v) => v,
            Err(e) => { eprintln!("makepad devhub preview: invalid response: {e}"); return 2; }
        };
        if let Some(e) = v.get("err").and_then(Value::as_str) {
            eprintln!("makepad devhub preview: {e}");
            code = 1;
            continue;
        }
        if json { println!("{line}"); continue; }
        let field = |key| v.get(key).and_then(Value::as_str).unwrap_or("");
        let rev = v.get("rev").and_then(Value::as_u64).unwrap_or(0);
        match a[0] {
            "add" => println!("{}", field("id")),
            "update" => println!("{} rev {rev}", field("id")),
            "rev-source" => print!("{}", field("source")),
            "progress" => println!("ok"),
            "remove" => println!("removed"),
            verb => match PreviewRecord::from_value(&v) {
                Some(r) if verb == "show" => print!("{}", card(&r)),
                Some(r) if verb == "wait" => print!("{}", wait_output(&r)),
                Some(r) => {
                    let working = r.working_note.is_some() || r.working_thought.is_some() || r.working_stream.is_some();
                    let flags = match (r.compile_ok == Some(false), working) {
                        (true, true) => "  (has errors, revising)",
                        (true, false) => "  (has errors)",
                        (false, true) => "  (revising)",
                        (false, false) => "",
                    };
                    println!("{}  rev {}  {:8}  from {}  {}{flags}", r.id, r.rev, r.status.word(), r.from, r.title);
                }
                None => { eprintln!("makepad devhub preview: invalid preview response"); return 2; }
            },
        }
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn tray() -> Judged {
        Judged { source: Source::Tray, chain: "pid 4242 makepad-app-aires, from 1 launchd".into(), why: String::new() }
    }

    fn agent() -> Judged {
        Judged { source: Source::Refused, chain: "pid 901 makepad-devhub, from 899 zsh, from 1211 claude".into(), why: "an agent's environment".into() }
    }

    fn call(p: &Previews, line: &str) -> Vec<Value> {
        let mut out = Vec::new();
        p.serve(line, &tray, &mut out);
        out.iter().map(|l| parse(l.as_bytes()).unwrap()).collect()
    }

    fn err(values: &[Value]) -> &str {
        values.first().and_then(|v| v.get("err")).and_then(Value::as_str).unwrap_or("")
    }

    fn shown(p: &Previews, id: &str) -> PreviewRecord {
        PreviewRecord::from_value(&call(p, &format!("show {{\"id\":\"{id}\"}}"))[0]).unwrap()
    }

    const ADD: &str = r#"add {"from":"neon","title":"AI Hub","size":"460x720","source":"Label{text: \"hi\"}\n"}"#;

    /// One store through its life: add, report, verdict (the user's alone, on the revision they
    /// looked at), update, remove, and what a restarted master reads back.
    #[test]
    fn a_preview_lives_from_add_to_remove_and_a_verdict_is_the_users() {
        let dir = std::env::temp_dir().join(format!("devhub-preview-{}-{}", std::process::id(), wall_ms()));
        let path = dir.join("preview.jsonl");
        let said = Arc::new(Mutex::new(Vec::new()));
        let publish: Publish = {
            let said = said.clone();
            Arc::new(move |r: Record| said.lock().unwrap().push((r.sev, r.line)))
        };
        let p = Previews::open(path.clone(), "hub", publish.clone());
        assert_eq!(call(&p, ADD)[0].get("id").and_then(Value::as_str), Some("P1"), "the first id");
        let r = shown(&p, "P1");
        assert_eq!((r.rev, r.status, r.compile_ok, r.size), (1, PreviewStatus::Pending, None, Some((460, 720))), "a new preview is pending and unevaluated");
        assert_eq!((r.question.as_str(), r.source.as_str()), (DEFAULT_QUESTION, "Label{text: \"hi\"}\n"), "the default question, the source whole");
        assert!(err(&call(&p, r#"add {"from":"neon","title":"x","source":"  "}"#)).contains("source is required"), "no empty source");
        assert!(err(&call(&p, r#"add {"from":"neon","title":"x","source":"View{}","size":"0x2"}"#)).contains("size is"), "no empty viewport");
        let listed = call(&p, "list {}");
        assert!(listed.len() == 1 && listed[0].get("source").is_none(), "a list carries no source unless asked: {listed:?}");
        assert!(call(&p, r#"list {"with_source":true}"#)[0].get("source").is_some(), "and does when asked");

        call(&p, r#"report {"id":"P1","rev":1,"ok":false,"errors":["2:3 no such property"]}"#);
        let r = shown(&p, "P1");
        assert_eq!((r.compile_ok, r.compile_errors, r.status), (Some(false), vec!["2:3 no such property".to_string()], PreviewStatus::Pending), "a report says whether it compiled and decides nothing");

        let mut out = Vec::new();
        p.serve(r#"verdict {"id":"P1","rev":1,"status":"approved"}"#, &agent, &mut out);
        assert!(out[0].contains("\"ok\":true"), "a JIT/agent-launched UI verdict is accepted: {out:?}");
        assert_eq!((shown(&p, "P1").status, shown(&p, "P1").verdict_source.as_deref()), (PreviewStatus::Approved, Some("jit")), "and records source=jit");
        assert!(said.lock().unwrap().iter().any(|(sev, l)| *sev == Sev::Info && l.contains("P1 rev 1") && l.contains("(jit)")), "the verdict is published with source=jit");
        assert!(err(&call(&p, r#"verdict {"id":"P1","rev":1,"status":"feedback","text":" "}"#)).contains("needs its text"), "feedback says something");
        assert!(err(&call(&p, r#"verdict {"id":"P1","rev":1,"status":"pending"}"#)).contains("approved, rejected or feedback"), "pending is no verdict");
        assert!(call(&p, r#"verdict {"id":"P1","rev":1,"status":"rejected","text":"Too dense"}"#)[0].get("ok").is_some(), "the tray's verdict is taken");
        let r = shown(&p, "P1");
        assert_eq!((r.status, r.verdict_text.as_deref(), r.verdict_source.as_deref(), r.verdict_ms.is_some()), (PreviewStatus::Rejected, Some("Too dense"), Some("aires"), true));
        let mut out = Vec::new();
        p.serve(r#"verdict {"id":"P1","rev":1,"status":"approved"}"#, &|| Judged { source: Source::Cli, chain: "pid 9 devhub".into(), why: String::new() }, &mut out);
        assert_eq!(shown(&p, "P1").verdict_source.as_deref(), Some("cli"), "the person's terminal may decide, and is named");

        assert_eq!(call(&p, r#"update {"id":"P1","source":"Label{text: \"two\"}"}"#)[0].get("rev").and_then(Value::as_u64), Some(2), "an update is the next revision");
        let r = shown(&p, "P1");
        assert_eq!((r.status, r.verdict_text, r.verdict_ms, r.compile_ok, r.compile_errors.len(), r.title.as_str(), r.size), (PreviewStatus::Pending, None, None, None, 0, "AI Hub", Some((460, 720))), "its verdict and report start over, its title and size stay");
        assert!(err(&call(&p, r#"verdict {"id":"P1","rev":99,"status":"approved"}"#)).contains("no rev 99"), "a verdict rejects a nonexistent revision");
        assert_eq!(call(&p, r#"report {"id":"P1","rev":1,"ok":true}"#)[0].get("stale").and_then(Value::as_bool), Some(true), "an old revision's report is stale");
        assert_eq!(shown(&p, "P1").compile_ok, None);
        call(&p, r#"report {"id":"P1","rev":2,"ok":true}"#);
        call(&p, r#"verdict {"id":"P1","rev":2,"status":"feedback","text":"Move the tabs up"}"#);
        call(&p, ADD);
        call(&p, r#"remove {"id":"P2"}"#);

        drop(p);
        let p = Previews::open(path.clone(), "hub", publish.clone());
        let r = shown(&p, "P1");
        assert_eq!((r.rev, r.compile_ok, r.status, r.verdict_text.as_deref()), (2, Some(true), PreviewStatus::Feedback, Some("Move the tabs up")), "a restarted master reads it all back");
        assert!(err(&call(&p, r#"show {"id":"P2"}"#)).contains("no preview P2"), "a removed one stays removed");
        assert_eq!(call(&p, ADD)[0].get("id").and_then(Value::as_str), Some("P3"), "and its id is never given again");
        assert!(std::fs::read_to_string(dir.join("preview-archive.jsonl")).unwrap().contains("\"P2\""), "the removed one is kept beside the store");
        assert!(!dir.join("ask.jsonl").exists(), "the preview store is its own");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Who a tray says gave a verdict is recorded, read back and shown; another caller's claim
    /// is not, an agent stays refused, and the next verdict or revision forgets it.
    #[test]
    fn a_trays_answered_by_persists_and_no_other_callers() {
        let dir = std::env::temp_dir().join(format!("devhub-preview-answered-by-{}-{}", std::process::id(), wall_ms()));
        let path = dir.join("preview.jsonl");
        let publish: Publish = Arc::new(|_| {});
        let p = Previews::open(path.clone(), "hub", publish.clone());
        call(&p, ADD);
        let claim = "verdict {\"id\":\"P1\",\"rev\":1,\"status\":\"approved\",\"answered_by\":\"Rik \u{b7} mobile\"}";
        let mut out = Vec::new();
        p.serve(claim, &agent, &mut out);
        assert!(out[0].contains("\"ok\":true"), "a JIT/agent-launched UI verdict is accepted: {out:?}");
        assert_eq!((shown(&p, "P1").verdict_source.as_deref(), shown(&p, "P1").answered_by), (Some("jit"), None), "source=jit and answered_by claim is ignored");
        call(&p, claim);
        assert_eq!(shown(&p, "P1").answered_by.as_deref(), Some("Rik \u{b7} mobile"), "the tray's is recorded");
        assert!(card(&shown(&p, "P1")).contains("verdict: approved (source=aires, answered_by=\"Rik \u{b7} mobile\")"), "show names who decided: {}", card(&shown(&p, "P1")));
        let waited = PreviewRecord::from_value(&call(&p, r#"wait {"id":"P1"}"#)[0]).unwrap();
        assert!(verdict_words(&waited).contains("answered_by=\"Rik \u{b7} mobile\""), "wait names who decided");
        // (the first open replays the appended lines, the second the compacted ones)
        drop(p);
        for _ in 0..2 {
            let again = Previews::open(path.clone(), "hub", publish.clone());
            assert_eq!(shown(&again, "P1").answered_by.as_deref(), Some("Rik \u{b7} mobile"), "a restarted master reads it back");
        }
        let p = Previews::open(path.clone(), "hub", publish.clone());
        p.serve(claim, &|| Judged { source: Source::Cli, chain: "pid 9 devhub".into(), why: String::new() }, &mut Vec::new());
        let r = shown(&p, "P1");
        assert_eq!((r.verdict_source.as_deref(), r.answered_by), (Some("cli"), None), "a terminal's claim is ignored, and the earlier name goes with its verdict");
        call(&p, claim);
        call(&p, r#"update {"id":"P1","source":"View{}"}"#);
        assert_eq!(shown(&p, "P1").answered_by, None, "a new revision starts over");
        assert!(!shown(&p, "P1").to_value(true).to_json().contains("answered_by"), "a record without it is as it was");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn blocked(p: &Arc<Previews>, line: &str) -> mpsc::Receiver<Vec<Value>> {
        let (p, line) = (p.clone(), line.to_string());
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || { let _ = send.send(call(&p, &line)); });
        receive
    }

    /// `wait` sleeps through reports and updates until a verdict wakes it; `follow` wakes at any
    /// change and carries no source.
    #[test]
    fn wait_wakes_on_a_verdict_and_follow_on_every_change() {
        let p = Previews::memory();
        call(&p, ADD);
        assert!(err(&call(&p, r#"wait {"id":"P9"}"#)).contains("no preview P9"));
        assert!(err(&call(&p, r#"wait {"id":"P1","timeout_ms":1}"#)).contains("timed out"), "a timed wait ends");
        let first = call(&p, r#"follow {"rev":0}"#);
        let rev = first[0].get("rev").and_then(Value::as_u64).unwrap();
        assert!(rev > 0 && first.len() == 2 && first[1].get("source").is_none(), "{first:?}");
        let follow = blocked(&p, &format!("follow {{\"rev\":{rev}}}"));
        let wait = blocked(&p, r#"wait {"id":"P1","since_rev":2}"#);
        assert!(follow.recv_timeout(Duration::from_millis(50)).is_err(), "a follow at the current revision waits");
        call(&p, r#"report {"id":"P1","rev":1,"ok":true}"#);
        assert_eq!(follow.recv_timeout(Duration::from_secs(5)).unwrap()[1].get("compile_ok").and_then(Value::as_bool), Some(true), "a report wakes the follow");
        let rev = call(&p, r#"follow {"rev":0}"#)[0].get("rev").and_then(Value::as_u64).unwrap();
        call(&p, r#"report {"id":"P1","rev":1,"ok":true}"#);
        assert_eq!(call(&p, r#"follow {"rev":0}"#)[0].get("rev").and_then(Value::as_u64), Some(rev), "a report that says nothing new changes nothing");
        // a verdict below the wanted revision does not end the wait
        call(&p, r#"verdict {"id":"P1","rev":1,"status":"approved"}"#);
        call(&p, r#"update {"id":"P1","source":"View{}"}"#);
        assert!(wait.recv_timeout(Duration::from_millis(50)).is_err(), "the wait is for revision 2");
        call(&p, r#"verdict {"id":"P1","rev":2,"status":"approved","text":"Ship it"}"#);
        let got = wait.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(PreviewRecord::from_value(&got[0]).map(|r| (r.rev, r.status)), Some((2, PreviewStatus::Approved)));
        let wait = blocked(&p, r#"wait {"id":"P1","since_rev":3}"#);
        assert!(wait.recv_timeout(Duration::from_millis(50)).is_err());
        call(&p, r#"remove {"id":"P1"}"#);
        assert!(err(&wait.recv_timeout(Duration::from_secs(5)).unwrap()).contains("removed"), "a removed preview ends its wait");
    }

    #[test]
    fn the_command_line_sends_the_source_inline_and_has_no_verdict() {
        let read = |path: &str| if path == "m.splash" { Ok("View{\n  Label{text: \"a\"}\n}".to_string()) } else { Err(format!("cannot read {path}")) };
        let line = |a: &[&str]| cli_request(a, &read);
        let (add, json) = line(&["add", "--from", "neon", "--title", "AI Hub", "--size", "460x720", "m.splash"]).unwrap();
        assert!(!add.contains('\n') && !json, "one request line: {add}");
        let p = Previews::memory();
        call(&p, &add);
        assert_eq!(shown(&p, "P1").source, "View{\n  Label{text: \"a\"}\n}", "the source arrives as the file has it");
        call(&p, &line(&["update", "P1", "m.splash", "--question", "Better?"]).unwrap().0);
        assert_eq!((shown(&p, "P1").rev, shown(&p, "P1").question.as_str()), (2, "Better?"));
        assert_eq!(line(&["wait", "P1", "--timeout", "2", "--json"]).unwrap(), (r#"wait {"id":"P1","timeout_ms":2000}"#.to_string(), true));
        assert!(line(&["add", "--title", "t", "m.splash"]).unwrap_err().contains("--from"));
        assert!(line(&["add", "--from", "a", "--title", "t", "none.splash"]).unwrap_err().contains("cannot read"));
        assert!(line(&["verdict", "P1"]).is_err(), "a verdict is given in aires");
        assert!(line(&["show", "P1", "--from", "x"]).is_err());
        assert!(card(&shown(&p, "P1")).contains("not yet evaluated"));
    }

    /// A 256 KB source crosses the control socket's service whole, and the peer the socket names
    /// is what judges a verdict.
    #[cfg(unix)]
    #[test]
    fn a_large_source_crosses_the_socket_whole() {
        use makepad_remote::link::{Client, Target};
        let socket = std::env::temp_dir().join(format!("dh-prev-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        let ep = makepad_remote::endpoint::Endpoint::new("preview-test");
        register(&ep, Previews::memory());
        makepad_remote::carrier::unix::listen_at(&ep, &socket).unwrap();
        let c = Client::new(Target::Unix(socket.clone()), "preview-test");
        let source = format!("// {}\nView{{}}\n", "é\"\\x".repeat(60_000));
        assert!(source.len() > 256 * 1024);
        let ask = |line: String| makepad_devhub_client::ask::ask(&c, None, "preview", &line).unwrap();
        assert!(ask(format!("add {}", obj(vec![("from", s("neon")), ("title", s("big")), ("source", s(&source))]).to_json()))[0].contains("P1"));
        let back = ask(r#"show {"id":"P1"}"#.to_string());
        assert_eq!(PreviewRecord::from_value(&parse(back[0].as_bytes()).unwrap()).map(|r| r.source), Some(source));
        // this test process judged by the socket's credentials: accepted regardless of agent env
        let judged = crate::askpeer::judge(std::process::id());
        let said = ask(r#"verdict {"id":"P1","rev":1,"status":"approved"}"#.to_string());
        assert!(said[0].contains("\"ok\":true"), "{said:?} for {judged:?}");
        let _ = std::fs::remove_file(&socket);
    }

    #[test]
    fn verdict_annotations_and_png_persist_validate_and_format() {
        let dir = std::env::temp_dir().join(format!("devhub-preview-ann-{}-{}", std::process::id(), wall_ms()));
        let path = dir.join("preview.jsonl");
        let publish: Publish = Arc::new(|_| {});
        let p = Previews::open(path.clone(), "hub", publish.clone());
        call(&p, ADD);

        // Minimal valid PNG bytes (8-byte magic + fake IHDR payload, enough for magic + byte roundtrip).
        let png_bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00";
        let png_b64 = makepad_network::digest::base64_encode(png_bytes);
        let ann1 = PreviewAnnotation {
            num: 1,
            x: 12.4,
            y: 34.6,
            w: 120.0,
            h: 32.0,
            widget_path: "bar_underline.st_under_on".into(),
            widget_text: "Flush Underline".into(),
            comment: "Make the underline 2px thicker".into(),
        };
        let ann2 = PreviewAnnotation {
            num: 2,
            x: 200.0,
            y: 90.0,
            w: 80.0,
            h: 40.0,
            widget_path: String::new(),
            widget_text: String::new(),
            comment: "Add breathing room here".into(),
        };

        // Non-PNG bytes are rejected cleanly and leave the record untouched.
        let bad_png = makepad_network::digest::base64_encode(b"not a png at all");
        let req_bad = format!(
            "verdict {}",
            obj(vec![
                ("id", s("P1")),
                ("rev", number(1)),
                ("status", s("rejected")),
                ("text", s("bad img")),
                ("image_png_b64", s(&bad_png)),
            ])
            .to_json()
        );
        assert!(err(&call(&p, &req_bad)).contains("PNG"), "non-PNG must be rejected");
        assert_eq!(shown(&p, "P1").status, PreviewStatus::Pending);

        // Oversized base64 payload (> 8 MiB decoded) is rejected before writing anything.
        let huge_b64 = "A".repeat((MAX_VERDICT_PNG_BYTES / 3 + 16) * 4);
        let req_huge = format!(
            "verdict {}",
            obj(vec![
                ("id", s("P1")),
                ("rev", number(1)),
                ("status", s("rejected")),
                ("text", s("too big")),
                ("image_png_b64", s(&huge_b64)),
            ])
            .to_json()
        );
        assert!(err(&call(&p, &req_huge)).contains("byte limit"), "oversized image must be rejected");
        assert!(!dir.join("preview-shots").exists(), "rejected images must not create shot files");

        // Feedback with empty text + non-empty annotations + valid PNG is accepted!
        let req_ok = format!(
            "verdict {}",
            obj(vec![
                ("id", s("P1")),
                ("rev", number(1)),
                ("status", s("feedback")),
                ("text", s("")),
                ("annotations", Value::Arr(vec![ann1.to_value(), ann2.to_value()])),
                ("image_png_b64", s(&png_b64)),
            ])
            .to_json()
        );
        assert_eq!(call(&p, &req_ok)[0].get("ok").and_then(Value::as_bool), Some(true));
        let r = shown(&p, "P1");
        assert_eq!(r.status, PreviewStatus::Feedback);
        assert_eq!(r.verdict_text, None);
        assert_eq!(r.annotations, vec![ann1.clone(), ann2.clone()]);
        let shot_path = r.verdict_image.as_ref().expect("annotated PNG path saved");
        assert!(shot_path.contains("preview-shots") && shot_path.contains("P1-v1-") && shot_path.ends_with(".png"), "{shot_path}");
        assert_eq!(std::fs::read(shot_path).unwrap(), png_bytes, "saved PNG matches exact bytes");

        // preview.jsonl must NOT store raw base64 image data.
        let raw_log = std::fs::read_to_string(&path).unwrap();
        assert!(!raw_log.contains("image_png_b64"), "jsonl must not bloat with base64 PNG");

        // Card and wait_output both format annotations and verdict_image cleanly.
        let shown_card = card(&r);
        assert!(shown_card.contains("#1 [12,35 120x32] (bar_underline.st_under_on | \"Flush Underline\"): Make the underline 2px thicker"), "{shown_card}");
        assert!(shown_card.contains("#2 [200,90 80x40]: Add breathing room here"), "{shown_card}");
        assert!(shown_card.contains(&format!("verdict_image: {shot_path}")), "{shown_card}");
        let wait_text = wait_output(&r);
        assert!(wait_text.contains("#1 [12,35 120x32]") && wait_text.contains(&format!("verdict_image: {shot_path}")), "{wait_text}");

        // Replay + compaction preserve annotations and verdict_image.
        drop(p);
        for _ in 0..2 {
            let reopened = Previews::open(path.clone(), "hub", publish.clone());
            let r2 = shown(&reopened, "P1");
            assert_eq!(r2.annotations, vec![ann1.clone(), ann2.clone()]);
            assert_eq!(r2.verdict_image.as_deref(), Some(shot_path.as_str()));
        }

        // Updating to rev 2 clears annotations and verdict_image cleanly.
        let p = Previews::open(path.clone(), "hub", publish.clone());
        call(&p, r#"update {"id":"P1","source":"View{}"}"#);
        let r3 = shown(&p, "P1");
        assert!(r3.annotations.is_empty() && r3.verdict_image.is_none());

        // Legacy JSON omitting annotations and verdict_image still parses cleanly.
        let legacy = parse(br#"{"id":"P9","rev":1,"from":"a","title":"t","question":"q","size":null,"created_ms":1,"updated_ms":1,"compile_ok":null,"compile_errors":[],"status":"pending","verdict_text":null,"verdict_source":null,"verdict_ms":null}"#).unwrap();
        let rec = PreviewRecord::from_value(&legacy).unwrap();
        assert!(rec.annotations.is_empty() && rec.verdict_image.is_none());

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn wait_wakes_immediately_on_compile_failure() {
        let p = Previews::memory();
        call(&p, ADD);

        // Waiting on rev 1 wakes immediately when report sets compile_ok = false.
        let wait = blocked(&p, r#"wait {"id":"P1","since_rev":1}"#);
        assert!(wait.recv_timeout(Duration::from_millis(50)).is_err(), "sleeps before evaluation");
        call(&p, r#"report {"id":"P1","rev":1,"ok":false,"errors":["2:3 unknown identifier `foo`"]}"#);
        let got = wait.recv_timeout(Duration::from_secs(5)).expect("wait must wake immediately on compile error");
        let rec = PreviewRecord::from_value(&got[0]).unwrap();
        assert_eq!(rec.status, PreviewStatus::Pending);
        assert_eq!(rec.compile_ok, Some(false));
        assert_eq!(rec.compile_errors, vec!["2:3 unknown identifier `foo`".to_string()]);
        let printed = wait_output(&rec);
        assert!(printed.contains("P1 rev 1 compile: failed") && printed.contains("2:3 unknown identifier `foo`"), "{printed}");

        // Waiting with since_rev=2 ignores rev 1's compile failure and wakes on rev 2's compile failure.
        let wait2 = blocked(&p, r#"wait {"id":"P1","since_rev":2}"#);
        assert!(wait2.recv_timeout(Duration::from_millis(50)).is_err(), "ignores rev 1 failure when since_rev=2");
        call(&p, r#"update {"id":"P1","source":"View{}"}"#);
        assert!(wait2.recv_timeout(Duration::from_millis(50)).is_err(), "rev 2 unevaluated still sleeps");
        call(&p, r#"report {"id":"P1","rev":2,"ok":false,"errors":["shader error"]}"#);
        let got2 = wait2.recv_timeout(Duration::from_secs(5)).expect("wait must wake on rev 2 compile failure");
        let rec2 = PreviewRecord::from_value(&got2[0]).unwrap();
        assert_eq!((rec2.rev, rec2.compile_ok), (2, Some(false)));
    }

    #[test]
    fn progress_live_updates_preserve_since_ms_clear_and_reset_on_update() {
        let dir = std::env::temp_dir().join(format!("devhub-preview-prog-{}-{}", std::process::id(), wall_ms()));
        let path = dir.join("preview.jsonl");
        let publish: Publish = Arc::new(|_| {});
        let p = Previews::open(path.clone(), "hub", publish.clone());
        call(&p, ADD);

        // CLI parser validates progress --note/--step/--clear combinations.
        let read = |_: &str| Ok(String::new());
        let (req1, _) = cli_request(&["progress", "P1", "--note", "Reading feedback", "--step", "reading"], &read).unwrap();
        let (req2, _) = cli_request(&["progress", "P1", "--note", "Tightening tab alignment", "--step", "editing"], &read).unwrap();
        let (req_clear, _) = cli_request(&["progress", "P1", "--clear"], &read).unwrap();
        assert!(cli_request(&["progress", "P1"], &read).unwrap_err().contains("--note"));
        assert!(cli_request(&["progress", "P1", "--clear", "--note", "x"], &read).unwrap_err().contains("cannot be combined"));

        // Progress wakes follow subscribers immediately.
        let rev = call(&p, r#"follow {"rev":0}"#)[0].get("rev").and_then(Value::as_u64).unwrap();
        let follow = blocked(&p, &format!("follow {{\"rev\":{rev}}}"));
        let ans1 = call(&p, &req1);
        assert_eq!(ans1[0].get("ok").and_then(Value::as_bool), Some(true));
        let since1 = ans1[0].get("since_ms").and_then(Value::as_u64).expect("since_ms set");
        let followed = follow.recv_timeout(Duration::from_secs(5)).expect("progress wakes follow");
        let f_rec = PreviewRecord::from_value(&followed[1]).unwrap();
        assert_eq!(f_rec.working_note.as_deref(), Some("Reading feedback"));
        assert_eq!(f_rec.working_step.as_deref(), Some("reading"));
        assert_eq!(f_rec.working_since_ms, Some(since1));

        // Second consecutive progress call preserves working_since_ms while updating note/step.
        std::thread::sleep(Duration::from_millis(5));
        let ans2 = call(&p, &req2);
        assert_eq!(ans2[0].get("since_ms").and_then(Value::as_u64), Some(since1), "since_ms preserved across consecutive updates");
        let r = shown(&p, "P1");
        assert_eq!(r.working_note.as_deref(), Some("Tightening tab alignment"));
        assert_eq!(r.working_step.as_deref(), Some("editing"));
        assert_eq!(r.working_since_ms, Some(since1));
        assert!(card(&r).contains("working: [editing] Tightening tab alignment"), "{}", card(&r));

        // Persists across reopen (replay + compaction).
        drop(p);
        for _ in 0..2 {
            let reopened = Previews::open(path.clone(), "hub", publish.clone());
            let r2 = shown(&reopened, "P1");
            assert_eq!(r2.working_note.as_deref(), Some("Tightening tab alignment"));
            assert_eq!(r2.working_step.as_deref(), Some("editing"));
            assert_eq!(r2.working_since_ms, Some(since1));
        }

        // --clear wipes all three fields cleanly.
        let p = Previews::open(path.clone(), "hub", publish.clone());
        call(&p, &req_clear);
        let cleared = shown(&p, "P1");
        assert_eq!((cleared.working_note, cleared.working_step, cleared.working_since_ms), (None, None, None));

        // Auto-clears when update bumps rev.
        call(&p, &req2);
        assert!(shown(&p, "P1").working_note.is_some());
        call(&p, r#"update {"id":"P1","source":"View{}"}"#);
        let updated = shown(&p, "P1");
        assert_eq!(updated.rev, 2);
        assert_eq!((updated.working_note, updated.working_step, updated.working_since_ms), (None, None, None));

        // Legacy record JSON without working_* fields still parses cleanly.
        let legacy = parse(br#"{"id":"P9","rev":1,"from":"a","title":"t","question":"q","size":null,"created_ms":1,"updated_ms":1,"compile_ok":null,"compile_errors":[],"status":"pending","verdict_text":null,"verdict_source":null,"verdict_ms":null}"#).unwrap();
        let rec = PreviewRecord::from_value(&legacy).unwrap();
        assert_eq!((rec.working_note, rec.working_step, rec.working_since_ms), (None, None, None));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn preview_revisions_persist_branch_and_allow_approving_or_branching_any_rev() {
        let dir = std::env::temp_dir().join(format!("devhub-preview-revs-{}-{}", std::process::id(), wall_ms()));
        let path = dir.join("preview.jsonl");
        let publish: Publish = Arc::new(|_| {});
        let p = Previews::open(path.clone(), "hub", publish.clone());

        // v1 on main
        call(&p, r#"add {"from":"neon","title":"Issues Nav","size":"1080x760","source":"View{Label{text: \"v1\"}}"}"#);
        let r1 = shown(&p, "P1");
        assert_eq!(r1.revisions.len(), 1);
        assert_eq!((r1.revisions[0].rev, r1.revisions[0].parent_rev, r1.revisions[0].branch.as_str()), (1, None, "main"));
        assert!(dir.join("preview-revs/P1-v1.splash").exists(), "v1 source persisted atomically");

        // v2 on main (parent 1) via CLI parser flags (--parent, --branch, --label, --prompt)
        let read = |name: &str| Ok(format!("View{{Label{{text: \"{name}\"}}}}"));
        let (u2, _) = cli_request(
            &["update", "P1", "v2", "--parent", "1", "--branch", "main", "--label", "Aligned sidebar", "--prompt", "Align rows"],
            &read,
        )
        .unwrap();
        let ans2 = call(&p, &u2);
        assert_eq!(ans2[0].get("rev").and_then(Value::as_u64), Some(2));
        assert_eq!(ans2[0].get("branch").and_then(Value::as_str), Some("main"));

        // v3 forked off v1 into branch alt-1
        let (u3, _) = cli_request(
            &["update", "P1", "v3", "--parent", "1", "--branch", "alt-1", "--label", "Compact rail", "--prompt", "Try compact rail"],
            &read,
        )
        .unwrap();
        let ans3 = call(&p, &u3);
        assert_eq!(ans3[0].get("rev").and_then(Value::as_u64), Some(3));
        assert_eq!(ans3[0].get("branch").and_then(Value::as_str), Some("alt-1"));

        // v4 continues main from v2
        let (u4, _) = cli_request(
            &["update", "P1", "v4", "--parent", "2", "--label", "Darker dividers"],
            &read,
        )
        .unwrap();
        let ans4 = call(&p, &u4);
        assert_eq!(ans4[0].get("rev").and_then(Value::as_u64), Some(4));
        assert_eq!(ans4[0].get("branch").and_then(Value::as_str), Some("main"), "inherits parent's branch when omitted");

        // Invalid parent_rev fails cleanly
        assert!(err(&call(&p, r#"update {"id":"P1","parent_rev":99,"source":"View{}"}"#)).contains("no parent_rev"));

        // rev_source serves every revision 1..=4 accurately
        for (rev, needle) in [(1u32, "v1"), (2, "v2"), (3, "v3"), (4, "v4")] {
            let (rs_req, _) = cli_request(&["rev-source", "P1", &rev.to_string()], &read).unwrap();
            let got = call(&p, &rs_req);
            assert_eq!(got[0].get("rev").and_then(Value::as_u64), Some(rev as u64));
            assert!(got[0].get("source").and_then(Value::as_str).unwrap().contains(needle), "{got:?}");
        }
        assert!(err(&call(&p, r#"rev_source {"id":"P1","rev":99}"#)).contains("no rev 99"));

        // Rejecting an earlier branch revision (v3 on alt-1 while head is v4) records verdict_rev = Some(3)
        // so the external AI subagent knows which revision to branch/iterate from!
        assert_eq!(
            call(&p, r#"verdict {"id":"P1","rev":3,"status":"rejected","text":"Make alt-1 wider"}"#)[0].get("ok").and_then(Value::as_bool),
            Some(true)
        );
        let after_rej = shown(&p, "P1");
        assert_eq!(after_rej.status, PreviewStatus::Rejected);
        assert_eq!(after_rej.verdict_rev, Some(3));
        assert_eq!(after_rej.approved_rev, None);
        let wait_rej = wait_output(&after_rej);
        assert!(wait_rej.contains("P1 rev 3 rejected") && wait_rej.contains("branch=alt-1") && wait_rej.contains("head=v4"), "{wait_rej}");
        let card_rej = card(&after_rej);
        assert!(card_rej.contains("verdict_rev: v3 (alt-1) (head is rev 4)"), "{card_rej}");

        // Approving historical rev 2 while head is rev 4 records approved_rev = Some(2) and verdict_rev = Some(2)
        assert_eq!(
            call(&p, r#"verdict {"id":"P1","rev":2,"status":"approved","text":"v2 wins"}"#)[0].get("ok").and_then(Value::as_bool),
            Some(true)
        );
        let after_ok = shown(&p, "P1");
        assert_eq!(after_ok.status, PreviewStatus::Approved);
        assert_eq!(after_ok.verdict_rev, Some(2));
        assert_eq!(after_ok.approved_rev, Some(2));

        // Nonexistent/future rev is still rejected
        assert!(err(&call(&p, r#"verdict {"id":"P1","rev":5,"status":"approved"}"#)).contains("no rev 5"));
        assert!(err(&call(&p, r#"verdict {"id":"P1","rev":0,"status":"rejected"}"#)).contains("no rev 0"));

        // Reopen (replay + compaction) preserves full revision graph, approved_rev, verdict_rev, and rev_source on disk
        drop(p);
        for _ in 0..2 {
            let reopened = Previews::open(path.clone(), "hub", publish.clone());
            let r = shown(&reopened, "P1");
            assert_eq!(r.rev, 4);
            assert_eq!(r.revisions.len(), 4);
            assert_eq!((r.revisions[2].parent_rev, r.revisions[2].branch.as_str(), r.revisions[2].label.as_str()), (Some(1), "alt-1", "Compact rail"));
            assert_eq!(r.status, PreviewStatus::Approved);
            assert_eq!(r.verdict_rev, Some(2));
            assert_eq!(r.approved_rev, Some(2));
            let s1 = call(&reopened, r#"rev_source {"id":"P1","rev":1}"#);
            assert!(s1[0].get("source").and_then(Value::as_str).unwrap().contains("v1"));
            let s3 = call(&reopened, r#"rev_source {"id":"P1","rev":3}"#);
            assert!(s3[0].get("source").and_then(Value::as_str).unwrap().contains("v3"));
        }

        // Legacy single-rev JSON synthesizes 1 main revision cleanly
        let legacy = parse(br#"{"id":"P9","rev":1,"from":"a","title":"t","question":"q","size":"400x300","created_ms":1,"updated_ms":5,"compile_ok":null,"compile_errors":[],"status":"pending","verdict_text":null,"verdict_source":null,"verdict_ms":null}"#).unwrap();
        let lrec = PreviewRecord::from_value(&legacy).unwrap();
        assert_eq!(lrec.revisions.len(), 1);
        assert_eq!((lrec.revisions[0].rev, lrec.revisions[0].branch.as_str(), lrec.revisions[0].size), (1, "main", Some([400, 300])));
        assert_eq!((lrec.verdict_rev, lrec.approved_rev), (None, None));

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn preview_progress_streams_thought_and_code_deltas_and_clears_on_update() {
        let dir = std::env::temp_dir().join(format!("devhub-preview-stream-{}-{}", std::process::id(), wall_ms()));
        let path = dir.join("preview.jsonl");
        let publish: Publish = Arc::new(|_| {});
        let p = Previews::open(path.clone(), "hub", publish.clone());
        call(&p, ADD);

        let read = |_: &str| Ok(String::new());
        // Start with note + step + initial thought delta
        let (r1, _) = cli_request(
            &["progress", "P1", "--note", "Refining header", "--step", "thinking", "--thought-delta", "Checking row alignment... "],
            &read,
        )
        .unwrap();
        let a1 = call(&p, &r1);
        let since = a1[0].get("since_ms").and_then(Value::as_u64).unwrap();

        // Stream follow-up thought-delta and stream-delta WITHOUT repeating --note: preserves note/step/since_ms!
        let rev = call(&p, r#"follow {"rev":0}"#)[0].get("rev").and_then(Value::as_u64).unwrap();
        let follow = blocked(&p, &format!("follow {{\"rev\":{rev}}}"));
        let (r2, _) = cli_request(
            &["progress", "P1", "--thought-delta", "Need Align{y: 0.5}.", "--stream-delta", "View{align: Align{y: 0.5}}\n"],
            &read,
        )
        .unwrap();
        let a2 = call(&p, &r2);
        assert_eq!(a2[0].get("since_ms").and_then(Value::as_u64), Some(since));

        let followed = follow.recv_timeout(Duration::from_secs(5)).expect("delta wakes follow immediately");
        let frec = PreviewRecord::from_value(&followed[1]).unwrap();
        assert_eq!(frec.working_note.as_deref(), Some("Refining header"));
        assert_eq!(frec.working_step.as_deref(), Some("thinking"));
        assert_eq!(frec.working_thought.as_deref(), Some("Checking row alignment... Need Align{y: 0.5}."));
        assert_eq!(frec.working_stream.as_deref(), Some("View{align: Align{y: 0.5}}\n"));

        // Appends a second stream chunk and enforces UTF-8-safe 64 KiB cap
        let big_chunk = "é".repeat(40_000); // 80,000 bytes (> 64 KiB)
        let req_big = format!("progress {}", obj(vec![("id", s("P1")), ("stream_delta", s(&big_chunk))]).to_json());
        call(&p, &req_big);
        let capped = shown(&p, "P1");
        let stream_str = capped.working_stream.as_deref().unwrap();
        assert!(stream_str.len() <= MAX_WORKING_STREAM_BYTES && !stream_str.is_empty());

        // Replace mode (`--thought` / `--stream`) overwrites cleanly and persists across reopen
        let (r3, _) = cli_request(&["progress", "P1", "--thought", "Done planning", "--stream", "<<<SEARCH\nA\n===\nB\n>>>"], &read).unwrap();
        call(&p, &r3);
        drop(p);
        let reopened = Previews::open(path.clone(), "hub", publish.clone());
        let r_re = shown(&reopened, "P1");
        assert_eq!(r_re.working_thought.as_deref(), Some("Done planning"));
        assert_eq!(r_re.working_stream.as_deref(), Some("<<<SEARCH\nA\n===\nB\n>>>"));

        // `update` clears both working_thought and working_stream automatically
        call(&reopened, r#"update {"id":"P1","source":"View{Label{text: \"v2\"}}"}"#);
        let after_upd = shown(&reopened, "P1");
        assert_eq!(
            (after_upd.working_note, after_upd.working_step, after_upd.working_since_ms, after_upd.working_thought, after_upd.working_stream),
            (None, None, None, None, None)
        );

        // `verdict` and `--clear` also clear working_thought and working_stream
        call(&reopened, &r3);
        assert!(shown(&reopened, "P1").working_stream.is_some());
        call(&reopened, r#"progress {"id":"P1","clear":true}"#);
        assert_eq!((shown(&reopened, "P1").working_thought, shown(&reopened, "P1").working_stream), (None, None));

        call(&reopened, &r3);
        call(&reopened, r#"verdict {"id":"P1","rev":2,"status":"approved"}"#);
        assert_eq!((shown(&reopened, "P1").working_thought, shown(&reopened, "P1").working_stream), (None, None));

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
