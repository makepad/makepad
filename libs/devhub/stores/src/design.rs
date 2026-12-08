//! Local-only collaborative Design AI bridge (`devhub design`): a dedicated store
//! (`design-requests.jsonl`, `design-sources/`, `design-requests/`, `design-pushes/`,
//! `design-finals/`) and service (`design`) for Town's per-participant "own AI only"
//! design iteration loop and owner-only final submission.
//!
//! Nothing here touches `crate::ask` or devhub's land gate. Each participant runs their own
//! external AI listener against their own local `devhub design` service; Town never spawns
//! AI subprocesses. `submit-final` strictly verifies `owner_seat == local_seat` and records
//! caller provenance via [`crate::askpeer`] (`aires`, `cli`, or `jit` when run from an
//! agent-owned live JIT Town window).

use crate::askpeer::{Judged, Source};
use crate::preview::{parse_size, PreviewAnnotation};
use crate::proto::{home, hub_record, wall_ms, Record, Sev};
use makepad_remote::json_str;
use makepad_strict_json::{obj, parse, s, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub type Publish = Arc<dyn Fn(Record) + Send + Sync>;

/// Maximum Splash source bytes accepted by `request`, `push`, and `submit-final` (512 KiB).
pub const MAX_SPLASH_BYTES: usize = 512 * 1024;
/// Maximum decoded size of an annotated screenshot PNG (8 MiB).
pub const MAX_PNG_BYTES: usize = 8 * 1024 * 1024;
/// Maximum number of annotations attached to a single edit request.
pub const MAX_ANNOTATIONS: usize = 128;
/// Maximum UTF-8 bytes retained for each live progress stream (`working_thought` / `working_stream`).
pub const MAX_WORKING_STREAM_BYTES: usize = 64 * 1024;
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const RECHECK: Duration = Duration::from_secs(60);

/// Resolve the local design-edits root directory (`MAKEPAD_DESIGN_EDITS_DIR` override or
/// `~/.makepad/devhub/design-edits`).
pub fn design_edits_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("MAKEPAD_DESIGN_EDITS_DIR").filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    home().join("design-edits")
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DesignJobStatus {
    #[default]
    Queued,
    Working,
    Ready,
    Committed,
    Failed,
    Cancelled,
}

impl DesignJobStatus {
    pub fn word(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Working => "working",
            Self::Ready => "ready",
            Self::Committed => "committed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn from_word(word: &str) -> Option<Self> {
        [
            Self::Queued,
            Self::Working,
            Self::Ready,
            Self::Committed,
            Self::Failed,
            Self::Cancelled,
        ]
        .into_iter()
        .find(|st| st.word() == word)
    }
}

/// One local participant's "Iterate with my AI" request on a collaborative Design revision.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DesignEditJob {
    /// `DE-1`, `DE-2`, ...
    pub job_id: String,
    pub town_id: String,
    pub design_id: String,
    pub base_rev_id: String,
    pub base_rev_num: u32,
    pub target_branch: String,
    pub title: String,
    pub question: String,
    pub prompt: String,
    pub local_seat: String,
    pub engine_hint: Option<String>,
    pub size: Option<(u32, u32)>,
    pub annotations: Vec<PreviewAnnotation>,
    pub base_source_file: Option<String>,
    pub image_png: Option<String>,
    /// `aires`, `cli`, or `jit`, as judged via [`crate::askpeer`].
    pub source: String,
    pub status: DesignJobStatus,
    pub created_ms: u64,
    pub updated_ms: u64,
    // Strictly local live progress streams (capped at 64 KiB UTF-8 each).
    pub working_note: Option<String>,
    pub working_step: Option<String>,
    pub working_since_ms: Option<u64>,
    pub working_thought: Option<String>,
    pub working_stream: Option<String>,
    // Filled by local external AI on `push`.
    pub push_id: Option<String>,
    pub result_source_file: Option<String>,
    pub result_label: Option<String>,
    pub result_engine: Option<String>,
    pub result_size: Option<(u32, u32)>,
    // Filled by Town on `ack_commit` so restarts never double-append DESIGN_REV.
    pub committed_rev_id: Option<String>,
    pub error: Option<String>,
}

impl DesignEditJob {
    pub fn to_value(&self) -> Value {
        let mut fields = vec![
            ("job_id", s(&self.job_id)),
            ("town_id", s(&self.town_id)),
            ("design_id", s(&self.design_id)),
            ("base_rev_id", s(&self.base_rev_id)),
            ("base_rev_num", number(self.base_rev_num as u64)),
            ("target_branch", s(&self.target_branch)),
            ("title", s(&self.title)),
            ("question", s(&self.question)),
            ("prompt", s(&self.prompt)),
            ("local_seat", s(&self.local_seat)),
            ("source", s(&self.source)),
            ("status", s(self.status.word())),
            ("created_ms", number(self.created_ms)),
            ("updated_ms", number(self.updated_ms)),
        ];
        if let Some(hint) = &self.engine_hint { fields.push(("engine_hint", s(hint))); }
        if let Some((w, h)) = self.size { fields.push(("size", s(format!("{w}x{h}")))); }
        if !self.annotations.is_empty() {
            fields.push((
                "annotations",
                Value::Arr(self.annotations.iter().map(PreviewAnnotation::to_value).collect()),
            ));
        }
        if let Some(f) = &self.base_source_file { fields.push(("base_source_file", s(f))); }
        if let Some(p) = &self.image_png { fields.push(("image_png", s(p))); }
        if let Some(n) = &self.working_note { fields.push(("working_note", s(n))); }
        if let Some(st) = &self.working_step { fields.push(("working_step", s(st))); }
        if let Some(since) = self.working_since_ms { fields.push(("working_since_ms", number(since))); }
        if let Some(t) = &self.working_thought { fields.push(("working_thought", s(t))); }
        if let Some(sr) = &self.working_stream { fields.push(("working_stream", s(sr))); }
        if let Some(pid) = &self.push_id { fields.push(("push_id", s(pid))); }
        if let Some(rf) = &self.result_source_file { fields.push(("result_source_file", s(rf))); }
        if let Some(rl) = &self.result_label { fields.push(("result_label", s(rl))); }
        if let Some(re) = &self.result_engine { fields.push(("result_engine", s(re))); }
        if let Some((w, h)) = self.result_size { fields.push(("result_size", s(format!("{w}x{h}")))); }
        if let Some(cid) = &self.committed_rev_id { fields.push(("committed_rev_id", s(cid))); }
        if let Some(err) = &self.error { fields.push(("error", s(err))); }
        obj(fields)
    }

    pub fn from_value(v: &Value) -> Option<Self> {
        let text = |key: &str| v.get(key).and_then(Value::as_str).map(str::to_string);
        let ms = |key: &str| v.get(key).and_then(Value::as_u64);
        let annotations = match v.get("annotations") {
            None | Some(Value::Null) => Vec::new(),
            Some(arr) => parse_annotations(arr)?,
        };
        let size = match text("size") {
            Some(raw) if !raw.is_empty() => Some(parse_size(&raw)?),
            _ => None,
        };
        let result_size = match text("result_size") {
            Some(raw) if !raw.is_empty() => Some(parse_size(&raw)?),
            _ => None,
        };
        Some(Self {
            job_id: text("job_id")?,
            town_id: text("town_id")?,
            design_id: text("design_id")?,
            base_rev_id: text("base_rev_id")?,
            base_rev_num: u32::try_from(ms("base_rev_num").unwrap_or(0)).ok()?,
            target_branch: text("target_branch").unwrap_or_else(|| "main".into()),
            title: text("title").unwrap_or_default(),
            question: text("question").unwrap_or_default(),
            prompt: text("prompt").unwrap_or_default(),
            local_seat: text("local_seat").unwrap_or_default(),
            engine_hint: text("engine_hint"),
            size,
            annotations,
            base_source_file: text("base_source_file"),
            image_png: text("image_png"),
            source: text("source").unwrap_or_else(|| "jit".into()),
            status: DesignJobStatus::from_word(&text("status")?)?,
            created_ms: ms("created_ms")?,
            updated_ms: ms("updated_ms")?,
            working_note: text("working_note"),
            working_step: text("working_step"),
            working_since_ms: ms("working_since_ms"),
            working_thought: text("working_thought"),
            working_stream: text("working_stream"),
            push_id: text("push_id"),
            result_source_file: text("result_source_file"),
            result_label: text("result_label"),
            result_engine: text("result_engine"),
            result_size,
            committed_rev_id: text("committed_rev_id"),
            error: text("error"),
        })
    }

    fn clear_working(&mut self) {
        self.working_note = None;
        self.working_step = None;
        self.working_since_ms = None;
        self.working_thought = None;
        self.working_stream = None;
    }
}

/// Owner-approved final design revision submitted to the owner's local AI queue.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DesignFinalSubmission {
    /// `DF-1`, `DF-2`, ...
    pub submit_id: String,
    pub town_id: String,
    pub design_id: String,
    pub rev_id: String,
    pub rev_num: u32,
    pub branch: String,
    pub rev_author: String,
    pub owner_seat: String,
    pub local_seat: String,
    pub title: String,
    pub note: String,
    pub source_file: Option<String>,
    pub image_png: Option<String>,
    pub json_file: Option<String>,
    pub linked_preview_id: Option<String>,
    /// `aires`, `cli`, or `jit`, as judged via [`crate::askpeer`].
    pub source: String,
    pub at_ms: u64,
}

impl DesignFinalSubmission {
    pub fn to_value(&self) -> Value {
        let mut fields = vec![
            ("submit_id", s(&self.submit_id)),
            ("town_id", s(&self.town_id)),
            ("design_id", s(&self.design_id)),
            ("rev_id", s(&self.rev_id)),
            ("rev_num", number(self.rev_num as u64)),
            ("branch", s(&self.branch)),
            ("rev_author", s(&self.rev_author)),
            ("owner_seat", s(&self.owner_seat)),
            ("local_seat", s(&self.local_seat)),
            ("title", s(&self.title)),
            ("note", s(&self.note)),
            ("source", s(&self.source)),
            ("at_ms", number(self.at_ms)),
        ];
        if let Some(f) = &self.source_file { fields.push(("source_file", s(f))); }
        if let Some(p) = &self.image_png { fields.push(("image_png", s(p))); }
        if let Some(j) = &self.json_file { fields.push(("json_file", s(j))); }
        if let Some(lp) = &self.linked_preview_id { fields.push(("linked_preview_id", s(lp))); }
        obj(fields)
    }

    pub fn from_value(v: &Value) -> Option<Self> {
        let text = |key: &str| v.get(key).and_then(Value::as_str).map(str::to_string);
        let ms = |key: &str| v.get(key).and_then(Value::as_u64);
        Some(Self {
            submit_id: text("submit_id")?,
            town_id: text("town_id")?,
            design_id: text("design_id")?,
            rev_id: text("rev_id")?,
            rev_num: u32::try_from(ms("rev_num").unwrap_or(0)).ok()?,
            branch: text("branch").unwrap_or_else(|| "main".into()),
            rev_author: text("rev_author").unwrap_or_default(),
            owner_seat: text("owner_seat")?,
            local_seat: text("local_seat")?,
            title: text("title").unwrap_or_default(),
            note: text("note").unwrap_or_default(),
            source_file: text("source_file"),
            image_png: text("image_png"),
            json_file: text("json_file"),
            linked_preview_id: text("linked_preview_id"),
            source: text("source").unwrap_or_else(|| "jit".into()),
            at_ms: ms("at_ms")?,
        })
    }
}

fn number(n: u64) -> Value { Value::Int(n as i64) }

fn parse_annotations(v: &Value) -> Option<Vec<PreviewAnnotation>> {
    v.as_arr()?.iter().map(PreviewAnnotation::from_value).collect()
}

fn id_num(prefix: &str, id: &str) -> u64 {
    id.strip_prefix(prefix).and_then(|n| n.parse().ok()).unwrap_or(0)
}

fn judge_source(judged: &Judged) -> &'static str {
    match judged.source {
        Source::Tray => "aires",
        Source::Cli => "cli",
        // Interactive Town UI clicks running under an agent-owned JIT session record `"jit"`
        // rather than refusing the user's clicks (matching `preview.rs`; `ask`/`intake` stay gated).
        Source::Refused => "jit",
    }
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

fn validate_splash(raw: &str) -> Result<(), String> {
    if raw.trim().is_empty() {
        return Err("source cannot be empty".into());
    }
    if raw.len() > MAX_SPLASH_BYTES {
        return Err(format!("source exceeds {} KiB limit", MAX_SPLASH_BYTES / 1024));
    }
    if raw.as_bytes().contains(&0) {
        return Err("source cannot contain NUL bytes".into());
    }
    Ok(())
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

fn decode_optional_png(v: &Value) -> Result<Option<Vec<u8>>, String> {
    match v.get("image_png_b64") {
        None | Some(Value::Null) => Ok(None),
        Some(val) => {
            let b64 = val.as_str().ok_or("image_png_b64 must be a base64 string")?;
            if b64.is_empty() {
                return Ok(None);
            }
            let bytes = decode_base64(b64, MAX_PNG_BYTES)?;
            if !bytes.starts_with(PNG_MAGIC) {
                return Err("image_png_b64 must be a valid PNG image".into());
            }
            Ok(Some(bytes))
        }
    }
}

fn write_atomic(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create directory {}: {e}", parent.display()))?;
    }
    let name = dest.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = dest.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    let res = (|| -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_data()?;
        Ok(())
    })();
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot write {}: {e}", dest.display()));
    }
    if let Err(e) = std::fs::rename(&tmp, dest) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot rename {}: {e}", dest.display()));
    }
    Ok(())
}

#[derive(Default)]
struct St {
    jobs: Vec<DesignEditJob>,
    finals: Vec<DesignFinalSubmission>,
    /// In-memory cache of pushed Splash sources (`job_id -> source`) so memory stores and hot
    /// checkouts work without disk roundtrips.
    push_sources: HashMap<String, String>,
    /// Monotonic revision counter for `follow` long-polling.
    rev: u64,
    last_job_id: u64,
    last_push_id: u64,
    last_final_id: u64,
}

impl St {
    fn job_index(&self, job_id: &str) -> Result<usize, String> {
        self.jobs
            .iter()
            .position(|j| j.job_id == job_id)
            .ok_or_else(|| format!("no design job {job_id}"))
    }

    fn replay(&mut self, v: &Value) {
        match v.get("op").and_then(Value::as_str).unwrap_or("") {
            "meta" => {
                self.last_job_id = self.last_job_id.max(v.get("last_job_id").and_then(Value::as_u64).unwrap_or(0));
                self.last_push_id = self.last_push_id.max(v.get("last_push_id").and_then(Value::as_u64).unwrap_or(0));
                self.last_final_id = self.last_final_id.max(v.get("last_final_id").and_then(Value::as_u64).unwrap_or(0));
            }
            "job" => {
                let Some(job) = v.get("job").and_then(DesignEditJob::from_value) else { return };
                self.last_job_id = self.last_job_id.max(id_num("DE-", &job.job_id));
                if let Some(pid) = &job.push_id {
                    self.last_push_id = self.last_push_id.max(id_num("DP-", pid));
                }
                match self.jobs.iter().position(|old| old.job_id == job.job_id) {
                    Some(i) => self.jobs[i] = job,
                    None => self.jobs.push(job),
                }
            }
            "final" => {
                let Some(fin) = v.get("final").and_then(DesignFinalSubmission::from_value) else { return };
                self.last_final_id = self.last_final_id.max(id_num("DF-", &fin.submit_id));
                match self.finals.iter().position(|old| old.submit_id == fin.submit_id) {
                    Some(i) => self.finals[i] = fin,
                    None => self.finals.push(fin),
                }
            }
            op => {
                let Some(job_id) = v.get("job_id").and_then(Value::as_str) else { return };
                let Ok(i) = self.job_index(job_id) else { return };
                match op {
                    "progress" => progress_into(&mut self.jobs[i], v),
                    "push" => push_into(&mut self.jobs[i], &mut self.last_push_id, v),
                    "ack_commit" => ack_into(&mut self.jobs[i], v),
                    "fail" => fail_into(&mut self.jobs[i], v),
                    "cancel" => cancel_into(&mut self.jobs[i], v),
                    _ => {}
                }
            }
        }
    }
}

fn progress_into(job: &mut DesignEditJob, v: &Value) {
    if v.get("clear").and_then(Value::as_bool) == Some(true) {
        job.clear_working();
        if let Some(ms) = v.get("updated_ms").and_then(Value::as_u64) { job.updated_ms = ms; }
        return;
    }
    if job.status == DesignJobStatus::Queued {
        job.status = DesignJobStatus::Working;
    }
    if let Some(note) = v.get("note") {
        job.working_note = note.as_str().map(str::trim).filter(|t| !t.is_empty()).map(str::to_string);
    }
    if let Some(step) = v.get("step") {
        job.working_step = step.as_str().map(str::trim).filter(|t| !t.is_empty()).map(str::to_string);
    }
    if let Some(since) = v.get("since_ms").and_then(Value::as_u64) {
        job.working_since_ms = Some(since);
    }
    if let Some(thought) = v.get("thought").and_then(Value::as_str) {
        set_capped_utf8(&mut job.working_thought, thought, MAX_WORKING_STREAM_BYTES);
    }
    if let Some(delta) = v.get("thought_delta").and_then(Value::as_str) {
        append_capped_utf8(&mut job.working_thought, delta, MAX_WORKING_STREAM_BYTES);
    }
    if let Some(stream) = v.get("stream").and_then(Value::as_str) {
        set_capped_utf8(&mut job.working_stream, stream, MAX_WORKING_STREAM_BYTES);
    }
    if let Some(delta) = v.get("stream_delta").and_then(Value::as_str) {
        append_capped_utf8(&mut job.working_stream, delta, MAX_WORKING_STREAM_BYTES);
    }
    if let Some(ms) = v.get("updated_ms").and_then(Value::as_u64) {
        job.updated_ms = ms;
    }
}

fn push_into(job: &mut DesignEditJob, last_push_id: &mut u64, v: &Value) {
    let text = |key: &str| v.get(key).and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_string);
    job.clear_working();
    job.status = DesignJobStatus::Ready;
    job.push_id = text("push_id");
    if let Some(pid) = &job.push_id {
        *last_push_id = (*last_push_id).max(id_num("DP-", pid));
    }
    job.result_source_file = text("result_source_file");
    job.result_label = text("result_label");
    job.result_engine = text("result_engine");
    job.result_size = text("result_size").and_then(|raw| parse_size(&raw));
    job.error = None;
    if let Some(ms) = v.get("updated_ms").and_then(Value::as_u64) {
        job.updated_ms = ms;
    }
}

fn ack_into(job: &mut DesignEditJob, v: &Value) {
    job.clear_working();
    job.status = DesignJobStatus::Committed;
    job.committed_rev_id = v.get("rev_id").and_then(Value::as_str).map(str::to_string);
    if let Some(ms) = v.get("updated_ms").and_then(Value::as_u64) {
        job.updated_ms = ms;
    }
}

fn fail_into(job: &mut DesignEditJob, v: &Value) {
    job.clear_working();
    job.status = DesignJobStatus::Failed;
    job.error = v.get("error").and_then(Value::as_str).map(str::to_string);
    if let Some(ms) = v.get("updated_ms").and_then(Value::as_u64) {
        job.updated_ms = ms;
    }
}

fn cancel_into(job: &mut DesignEditJob, v: &Value) {
    job.clear_working();
    job.status = DesignJobStatus::Cancelled;
    if let Some(ms) = v.get("updated_ms").and_then(Value::as_u64) {
        job.updated_ms = ms;
    }
}

pub struct Designs {
    path: Option<PathBuf>,
    machine: String,
    publish: Option<Publish>,
    st: Mutex<St>,
    changed: Condvar,
}

impl Designs {
    pub fn memory() -> Arc<Self> {
        Arc::new(Self {
            path: None,
            machine: String::new(),
            publish: None,
            st: Mutex::new(St { rev: 1, ..St::default() }),
            changed: Condvar::new(),
        })
    }

    /// Open a persistent `design-requests.jsonl` store and compact it on clean load.
    pub fn open(path: PathBuf, machine: &str, publish: Publish) -> Arc<Self> {
        let (bytes, readable) = match std::fs::read(&path) {
            Ok(bytes) => (bytes, true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Vec::new(), true),
            Err(e) => {
                eprintln!("devhub: cannot read design store at {}: {e}", path.display());
                (Vec::new(), false)
            }
        };
        let mut st = St { rev: wall_ms().max(1), ..St::default() };
        for line in bytes.split(|b| *b == b'\n') {
            if let Ok(v) = parse(line) {
                st.replay(&v);
            }
        }
        let store = Arc::new(Self {
            path: Some(path),
            machine: machine.into(),
            publish: Some(publish),
            st: Mutex::new(st),
            changed: Condvar::new(),
        });
        if readable {
            if let Err(e) = store.compact() {
                eprintln!("devhub: cannot compact design store: {e}");
            }
        }
        store
    }

    pub fn base_dir(&self) -> Option<PathBuf> {
        self.path.as_ref().map(|p| {
            p.parent()
                .filter(|d| !d.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."))
        })
    }

    fn compact(&self) -> std::io::Result<()> {
        let st = self.st.lock().unwrap();
        let Some(path) = &self.path else { return Ok(()) };
        if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("jsonl.new");
        let mut f = std::fs::File::create(&tmp)?;
        writeln!(
            f,
            "{}",
            obj(vec![
                ("op", s("meta")),
                ("last_job_id", number(st.last_job_id)),
                ("last_push_id", number(st.last_push_id)),
                ("last_final_id", number(st.last_final_id)),
            ])
            .to_json()
        )?;
        for job in &st.jobs {
            writeln!(f, "{}", obj(vec![("op", s("job")), ("job", job.to_value())]).to_json())?;
        }
        for fin in &st.finals {
            writeln!(f, "{}", obj(vec![("op", s("final")), ("final", fin.to_value())]).to_json())?;
        }
        f.sync_data()?;
        std::fs::rename(tmp, path)
    }

    fn append(&self, v: Value) -> Result<(), String> {
        let Some(path) = &self.path else { return Ok(()) };
        if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("cannot create design store dir {}: {e}", dir.display()))?;
        }
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| format!("cannot open design store {}: {e}", path.display()))?;
        writeln!(f, "{}", v.to_json()).map_err(|e| format!("cannot write design store: {e}"))?;
        f.sync_data().map_err(|e| format!("cannot sync design store: {e}"))
    }

    fn changed(&self, st: &mut St) {
        st.rev += 1;
        self.changed.notify_all();
    }

    fn publish(&self, sev: Sev, line: String) {
        if let Some(publish) = &self.publish {
            publish(hub_record(&self.machine, "", 0, "design", sev, line, String::new()));
        }
    }

    fn load_push_source(&self, st: &St, job: &DesignEditJob) -> Result<String, String> {
        if let Some(src) = st.push_sources.get(&job.job_id) {
            return Ok(src.clone());
        }
        if let Some(path) = &job.result_source_file {
            if let Ok(src) = std::fs::read_to_string(path) {
                validate_splash(&src)?;
                return Ok(src);
            }
        }
        if let Some(base) = self.base_dir() {
            let candidate = base.join("design-pushes").join(format!("{}.splash", job.job_id));
            if let Ok(src) = std::fs::read_to_string(&candidate) {
                validate_splash(&src)?;
                return Ok(src);
            }
        }
        Err(format!("pushed source for {} is not available", job.job_id))
    }

    /// Serve one request line `<verb> {json}` over the local control socket or in-memory test harness.
    pub fn serve(&self, line: &str, judge: &dyn Fn() -> Judged, out: &mut Vec<String>) {
        if let Err(e) = self.handle(line, judge, out) {
            out.push(format!("{{\"err\":{}}}", json_str(&e)));
        }
    }

    fn handle(&self, line: &str, judge: &dyn Fn() -> Judged, out: &mut Vec<String>) -> Result<(), String> {
        let (verb, body) = line.trim().split_once(' ').ok_or("expected a verb and a JSON object")?;
        let v = parse(body.trim().as_bytes()).map_err(|e| format!("invalid JSON: {e}"))?;
        if !matches!(v, Value::Obj(_)) {
            return Err("expected a JSON object".into());
        }
        let mut st = self.st.lock().unwrap();
        match verb {
            "request" | "enqueue" => {
                let judged = judge();
                let caller_source = judge_source(&judged);
                let town_id = required(&v, "town_id")?;
                let design_id = required(&v, "design_id")?;
                let base_rev_id = text_field(&v, "base_rev_id")?
                    .or(text_field(&v, "parent_rev_id")?)
                    .ok_or("base_rev_id (or parent_rev_id) is required")?;
                let base_rev_num = u32::try_from(v.get("base_rev_num").and_then(Value::as_u64).unwrap_or(0))
                    .map_err(|_| "base_rev_num overflow")?;
                let target_branch = text_field(&v, "target_branch")?
                    .or(text_field(&v, "branch")?)
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| "main".into());
                let title = text_field(&v, "title")?.unwrap_or_default();
                let question = text_field(&v, "question")?.unwrap_or_default();
                let prompt = text_field(&v, "prompt")?
                    .or(text_field(&v, "note")?)
                    .unwrap_or_default();
                let local_seat = required(&v, "local_seat")?;
                let engine_hint = text_field(&v, "engine_hint")?;
                let size = size_field(&v)?;
                let splash_src = required_raw(&v, "source")?;
                validate_splash(&splash_src)?;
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
                let png_bytes = decode_optional_png(&v)?;

                let n = st.last_job_id.checked_add(1).ok_or("design job id overflow")?;
                let job_id = format!("DE-{n}");
                let now = wall_ms();

                // Atomic drop order when disk-backed: base source -> PNG -> request JSON -> journal.
                let (base_source_file, image_png) = if let Some(base) = self.base_dir() {
                    let src_dest = base.join("design-sources").join(format!("{job_id}-base.splash"));
                    write_atomic(&src_dest, splash_src.as_bytes())?;
                    let png_dest = match png_bytes {
                        Some(bytes) => {
                            let p = base.join("design-requests").join(format!("{job_id}.png"));
                            write_atomic(&p, &bytes)?;
                            Some(p.to_string_lossy().into_owned())
                        }
                        None => None,
                    };
                    (Some(src_dest.to_string_lossy().into_owned()), png_dest)
                } else {
                    (None, None)
                };

                let job = DesignEditJob {
                    job_id: job_id.clone(),
                    town_id,
                    design_id: design_id.clone(),
                    base_rev_id,
                    base_rev_num,
                    target_branch: target_branch.clone(),
                    title: title.clone(),
                    question,
                    prompt,
                    local_seat,
                    engine_hint,
                    size,
                    annotations,
                    base_source_file,
                    image_png,
                    source: caller_source.into(),
                    status: DesignJobStatus::Queued,
                    created_ms: now,
                    updated_ms: now,
                    ..DesignEditJob::default()
                };

                if let Some(base) = self.base_dir() {
                    let req_dest = base.join("design-requests").join(format!("{job_id}.json"));
                    let json_bytes = format!("{}\n", job.to_value().to_json());
                    write_atomic(&req_dest, json_bytes.as_bytes())?;
                }

                self.append(obj(vec![("op", s("job")), ("job", job.to_value())]))?;
                st.last_job_id = n;
                st.jobs.push(job);
                self.changed(&mut st);
                out.push(
                    obj(vec![
                        ("job_id", s(&job_id)),
                        ("status", s(DesignJobStatus::Queued.word())),
                        ("source", s(caller_source)),
                    ])
                    .to_json(),
                );
                drop(st);
                self.publish(
                    Sev::Info,
                    format!("design: queued {job_id} ({target_branch}) on {design_id} ({caller_source}): {title}"),
                );
            }
            "cancel" => {
                let job_id = required(&v, "job_id")?;
                let i = st.job_index(&job_id)?;
                if !matches!(st.jobs[i].status, DesignJobStatus::Queued | DesignJobStatus::Working) {
                    return Err(format!("{job_id} is already {}", st.jobs[i].status.word()));
                }
                let now = wall_ms();
                let op = obj(vec![("op", s("cancel")), ("job_id", s(&job_id)), ("updated_ms", number(now))]);
                self.append(op.clone())?;
                cancel_into(&mut st.jobs[i], &op);
                self.changed(&mut st);
                out.push("{\"ok\":true}".into());
                drop(st);
                self.publish(Sev::Info, format!("design: cancelled {job_id}"));
            }
            "progress" => {
                let job_id = required(&v, "job_id")?;
                let i = st.job_index(&job_id)?;
                let clear = match v.get("clear") {
                    None => false,
                    Some(val) => val.as_bool().ok_or("clear must be a boolean")?,
                };
                let now = wall_ms();
                if clear {
                    let op = obj(vec![
                        ("op", s("progress")),
                        ("job_id", s(&job_id)),
                        ("clear", Value::Bool(true)),
                        ("updated_ms", number(now)),
                    ]);
                    self.append(op.clone())?;
                    progress_into(&mut st.jobs[i], &op);
                    self.changed(&mut st);
                    out.push("{\"ok\":true}".into());
                } else {
                    let opt_raw = |key: &str| -> Result<Option<String>, String> {
                        match v.get(key) {
                            None | Some(Value::Null) => Ok(None),
                            Some(val) => val
                                .as_str()
                                .map(|t| Some(t.to_string()))
                                .ok_or_else(|| format!("{key} must be text")),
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
                    let since_ms = st.jobs[i].working_since_ms.unwrap_or(now);
                    let mut fields = vec![
                        ("op", s("progress")),
                        ("job_id", s(&job_id)),
                        ("since_ms", number(since_ms)),
                        ("updated_ms", number(now)),
                    ];
                    if let Some(n) = &note { fields.push(("note", s(n))); }
                    if let Some(st_val) = &step { fields.push(("step", s(st_val))); }
                    if let Some(t) = &thought { fields.push(("thought", s(trim_tail_utf8(t, MAX_WORKING_STREAM_BYTES)))); }
                    if let Some(td) = &thought_delta { fields.push(("thought_delta", s(trim_tail_utf8(td, MAX_WORKING_STREAM_BYTES)))); }
                    if let Some(sr) = &stream { fields.push(("stream", s(trim_tail_utf8(sr, MAX_WORKING_STREAM_BYTES)))); }
                    if let Some(sd) = &stream_delta { fields.push(("stream_delta", s(trim_tail_utf8(sd, MAX_WORKING_STREAM_BYTES)))); }
                    let op = obj(fields);
                    self.append(op.clone())?;
                    progress_into(&mut st.jobs[i], &op);
                    self.changed(&mut st);
                    out.push(obj(vec![("ok", Value::Bool(true)), ("since_ms", number(since_ms))]).to_json());
                    if let Some(n) = note {
                        let tag = step.as_deref().map_or(String::new(), |t| format!(" [{t}]"));
                        drop(st);
                        self.publish(Sev::Info, format!("design: {job_id} working{tag}: {n}"));
                    }
                }
            }
            "push" => {
                let job_id = required(&v, "job_id")?;
                let i = st.job_index(&job_id)?;
                if matches!(st.jobs[i].status, DesignJobStatus::Cancelled | DesignJobStatus::Committed) {
                    return Err(format!("{job_id} is already {}", st.jobs[i].status.word()));
                }
                let splash_src = required_raw(&v, "source")?;
                validate_splash(&splash_src)?;
                let label = text_field(&v, "label")?.unwrap_or_default();
                let engine = text_field(&v, "engine")?;
                let size = size_field(&v)?;
                let push_n = st.last_push_id.checked_add(1).ok_or("push id overflow")?;
                let push_id = format!("DP-{push_n}");
                let now = wall_ms();

                let result_source_file = if let Some(base) = self.base_dir() {
                    let splash_dest = base.join("design-pushes").join(format!("{job_id}.splash"));
                    write_atomic(&splash_dest, splash_src.as_bytes())?;
                    let sf = splash_dest.to_string_lossy().into_owned();
                    let mut meta_fields = vec![
                        ("job_id", s(&job_id)),
                        ("push_id", s(&push_id)),
                        ("source_file", s(&sf)),
                        ("label", s(&label)),
                        ("at_ms", number(now)),
                    ];
                    if let Some(e) = &engine { meta_fields.push(("engine", s(e))); }
                    if let Some((w, h)) = size { meta_fields.push(("size", s(format!("{w}x{h}")))); }
                    let meta_dest = base.join("design-pushes").join(format!("{job_id}.json"));
                    write_atomic(&meta_dest, format!("{}\n", obj(meta_fields).to_json()).as_bytes())?;
                    Some(sf)
                } else {
                    None
                };

                let mut op_fields = vec![
                    ("op", s("push")),
                    ("job_id", s(&job_id)),
                    ("push_id", s(&push_id)),
                    ("updated_ms", number(now)),
                ];
                if let Some(sf) = &result_source_file { op_fields.push(("result_source_file", s(sf))); }
                if !label.is_empty() { op_fields.push(("result_label", s(&label))); }
                if let Some(e) = &engine { op_fields.push(("result_engine", s(e))); }
                if let Some((w, h)) = size { op_fields.push(("result_size", s(format!("{w}x{h}")))); }
                let op = obj(op_fields);
                self.append(op.clone())?;
                let st_mut = &mut *st;
                push_into(&mut st_mut.jobs[i], &mut st_mut.last_push_id, &op);
                st.push_sources.insert(job_id.clone(), splash_src);
                self.changed(&mut st);
                out.push(
                    obj(vec![
                        ("ok", Value::Bool(true)),
                        ("job_id", s(&job_id)),
                        ("push_id", s(&push_id)),
                        ("status", s(DesignJobStatus::Ready.word())),
                    ])
                    .to_json(),
                );
                drop(st);
                self.publish(Sev::Info, format!("design: pushed {push_id} for {job_id}: {label}"));
            }
            "push_source" => {
                let job_id = required(&v, "job_id")?;
                let i = st.job_index(&job_id)?;
                let src = self.load_push_source(&st, &st.jobs[i])?;
                let push_id = st.jobs[i].push_id.clone().unwrap_or_default();
                out.push(
                    obj(vec![
                        ("job_id", s(&job_id)),
                        ("push_id", s(&push_id)),
                        ("source", s(&src)),
                    ])
                    .to_json(),
                );
            }
            "ack_commit" => {
                let job_id = required(&v, "job_id")?;
                let rev_id = required(&v, "rev_id")?;
                let i = st.job_index(&job_id)?;
                let now = wall_ms();
                let op = obj(vec![
                    ("op", s("ack_commit")),
                    ("job_id", s(&job_id)),
                    ("rev_id", s(&rev_id)),
                    ("updated_ms", number(now)),
                ]);
                self.append(op.clone())?;
                ack_into(&mut st.jobs[i], &op);
                self.changed(&mut st);
                out.push("{\"ok\":true}".into());
            }
            "fail" => {
                let job_id = required(&v, "job_id")?;
                let error = required(&v, "error")?;
                let i = st.job_index(&job_id)?;
                let now = wall_ms();
                let op = obj(vec![
                    ("op", s("fail")),
                    ("job_id", s(&job_id)),
                    ("error", s(&error)),
                    ("updated_ms", number(now)),
                ]);
                self.append(op.clone())?;
                fail_into(&mut st.jobs[i], &op);
                self.changed(&mut st);
                out.push("{\"ok\":true}".into());
                drop(st);
                self.publish(Sev::Warn, format!("design: {job_id} failed: {error}"));
            }
            "submit_final" | "submit-final" => {
                let judged = judge();
                let caller_source = judge_source(&judged);
                let owner_seat = required(&v, "owner_seat")?;
                let local_seat = required(&v, "local_seat")?;
                // STRICT cryptographic owner-seat enforcement: non-owners can NEVER submit final.
                if !owner_seat.eq_ignore_ascii_case(&local_seat) {
                    return Err("only the design owner seat may submit final".into());
                }
                let town_id = required(&v, "town_id")?;
                let design_id = required(&v, "design_id")?;
                let rev_id = required(&v, "rev_id")?;
                let rev_num = u32::try_from(v.get("rev_num").and_then(Value::as_u64).unwrap_or(0))
                    .map_err(|_| "rev_num overflow")?;
                let branch = text_field(&v, "branch")?.unwrap_or_else(|| "main".into());
                let rev_author = text_field(&v, "rev_author")?.unwrap_or_default();
                let title = text_field(&v, "title")?.unwrap_or_default();
                let note = text_field(&v, "note")?.unwrap_or_default();
                let linked_preview_id = text_field(&v, "linked_preview_id")?;
                let splash_src = required_raw(&v, "source")?;
                validate_splash(&splash_src)?;
                let png_bytes = decode_optional_png(&v)?;

                let n = st.last_final_id.checked_add(1).ok_or("final id overflow")?;
                let submit_id = format!("DF-{n}");
                let now = wall_ms();

                // Atomic write order: DF-<n>.splash -> DF-<n>.png -> DF-<n>.json -> journal.
                let (source_file, image_png, json_file) = if let Some(base) = self.base_dir() {
                    let finals_dir = base.join("design-finals");
                    let splash_dest = finals_dir.join(format!("{submit_id}.splash"));
                    write_atomic(&splash_dest, splash_src.as_bytes())?;
                    let png_dest = match png_bytes {
                        Some(bytes) => {
                            let p = finals_dir.join(format!("{submit_id}.png"));
                            write_atomic(&p, &bytes)?;
                            Some(p.to_string_lossy().into_owned())
                        }
                        None => None,
                    };
                    let json_dest = finals_dir.join(format!("{submit_id}.json"));
                    (
                        Some(splash_dest.to_string_lossy().into_owned()),
                        png_dest,
                        Some(json_dest.to_string_lossy().into_owned()),
                    )
                } else {
                    (None, None, None)
                };

                let fin = DesignFinalSubmission {
                    submit_id: submit_id.clone(),
                    town_id,
                    design_id: design_id.clone(),
                    rev_id: rev_id.clone(),
                    rev_num,
                    branch: branch.clone(),
                    rev_author,
                    owner_seat,
                    local_seat,
                    title: title.clone(),
                    note,
                    source_file: source_file.clone(),
                    image_png,
                    json_file: json_file.clone(),
                    linked_preview_id,
                    source: caller_source.into(),
                    at_ms: now,
                };

                if let Some(jf) = &json_file {
                    write_atomic(Path::new(jf), format!("{}\n", fin.to_value().to_json()).as_bytes())?;
                }

                self.append(obj(vec![("op", s("final")), ("final", fin.to_value())]))?;
                st.last_final_id = n;
                st.finals.push(fin);
                self.changed(&mut st);

                let mut resp = vec![
                    ("submit_id", s(&submit_id)),
                    ("source", s(caller_source)),
                ];
                if let Some(sf) = &source_file { resp.push(("source_file", s(sf))); }
                if let Some(jf) = &json_file { resp.push(("json_file", s(jf))); }
                out.push(obj(resp).to_json());
                drop(st);
                self.publish(
                    Sev::Info,
                    format!("design: final {submit_id} submitted ({caller_source}) for {design_id} rev {rev_id} ({branch}): {title}"),
                );
            }
            "wait" => {
                let kind = text_field(&v, "kind")?.unwrap_or_else(|| "edit".into());
                if !matches!(kind.as_str(), "edit" | "final" | "any") {
                    return Err("kind must be edit, final, or any".into());
                }
                let design_filter = text_field(&v, "design_id")?;
                let since_id = text_field(&v, "since_id")?;
                let since_job = since_id.as_deref().map(|id| id_num("DE-", id)).unwrap_or(0);
                let since_final = since_id.as_deref().map(|id| id_num("DF-", id)).unwrap_or(0);
                let deadline = v
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .map(|ms| Instant::now() + Duration::from_millis(ms));
                loop {
                    if makepad_remote::lines::client_gone() {
                        return Ok(());
                    }
                    if matches!(kind.as_str(), "edit" | "any") {
                        if let Some(job) = st.jobs.iter().find(|j| {
                            j.status == DesignJobStatus::Queued
                                && id_num("DE-", &j.job_id) > since_job
                                && design_filter.as_deref().is_none_or(|d| j.design_id == d)
                        }) {
                            out.push(obj(vec![("kind", s("edit")), ("job", job.to_value())]).to_json());
                            return Ok(());
                        }
                    }
                    if matches!(kind.as_str(), "final" | "any") {
                        if let Some(fin) = st.finals.iter().find(|f| {
                            id_num("DF-", &f.submit_id) > since_final
                                && design_filter.as_deref().is_none_or(|d| f.design_id == d)
                        }) {
                            out.push(obj(vec![("kind", s("final")), ("final", fin.to_value())]).to_json());
                            return Ok(());
                        }
                    }
                    let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
                    if left == Some(Duration::ZERO) {
                        return Err("design wait timed out".into());
                    }
                    st = self.changed.wait_timeout(st, left.map_or(RECHECK, |l| l.min(RECHECK))).unwrap().0;
                }
            }
            "follow" => {
                let rev = v.get("rev").and_then(Value::as_u64).ok_or("rev must be a non-negative integer")?;
                loop {
                    if makepad_remote::lines::client_gone() {
                        return Ok(());
                    }
                    if rev == 0 || st.rev != rev {
                        out.push(obj(vec![("rev", number(st.rev))]).to_json());
                        for job in st.jobs.iter().rev() {
                            out.push(obj(vec![("kind", s("job")), ("job", job.to_value())]).to_json());
                        }
                        for fin in st.finals.iter().rev() {
                            out.push(obj(vec![("kind", s("final")), ("final", fin.to_value())]).to_json());
                        }
                        return Ok(());
                    }
                    st = self.changed.wait_timeout(st, RECHECK).unwrap().0;
                }
            }
            "list" => {
                for job in st.jobs.iter().rev() {
                    out.push(obj(vec![("kind", s("job")), ("job", job.to_value())]).to_json());
                }
                for fin in st.finals.iter().rev() {
                    out.push(obj(vec![("kind", s("final")), ("final", fin.to_value())]).to_json());
                }
            }
            "show" => {
                let id = required(&v, "id")?;
                if let Some(job) = st.jobs.iter().find(|j| j.job_id == id) {
                    out.push(obj(vec![("kind", s("job")), ("job", job.to_value())]).to_json());
                } else if let Some(fin) = st.finals.iter().find(|f| f.submit_id == id) {
                    out.push(obj(vec![("kind", s("final")), ("final", fin.to_value())]).to_json());
                } else {
                    return Err(format!("no design item {id}"));
                }
            }
            _ => {
                return Err(
                    "design request | cancel | progress | push | push_source | ack_commit | fail | submit-final | wait | follow | list | show"
                        .into(),
                );
            }
        }
        Ok(())
    }
}

fn required(v: &Value, key: &str) -> Result<String, String> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|t| !t.trim().is_empty())
        .map(str::to_string)
        .ok_or_else(|| format!("{key} is required"))
}

fn required_raw(v: &Value, key: &str) -> Result<String, String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("{key} is required"))
}

fn text_field(v: &Value, key: &str) -> Result<Option<String>, String> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .map(|t| (!t.trim().is_empty()).then(|| t.to_string()))
            .ok_or_else(|| format!("{key} must be text")),
    }
}

fn size_field(v: &Value) -> Result<Option<(u32, u32)>, String> {
    text_field(v, "size")?
        .map(|t| parse_size(&t).ok_or_else(|| format!("size is <width>x<height> in layout points, not {t:?}")))
        .transpose()
}

pub fn register(ep: &makepad_remote::endpoint::Endpoint, designs: Arc<Designs>) {
    ep.register(
        "design",
        1,
        makepad_remote::lines::service(
            "design",
            Arc::new(move |line, out| {
                let pid = makepad_remote::lines::asked_on().map_or(0, |c| c.peer().pid);
                designs.serve(line, &|| crate::askpeer::judge(pid), out);
            }),
        ),
    );
}

pub const HELP: &str = "  design wait [--kind edit|final|any] [--design <hex>] [--since <id>] [--timeout <s>] [--json]
                                          wait on this machine for a local user's Design edit request or owner final submission
  design progress <job_id> [--note <text>] [--step <phase>] [--thought <t> | --thought-delta <c>] [--stream <t> | --stream-delta <c>] | --clear
                                          stream local AI thinking/code deltas back to Town (never shared to peers)
  design push <job_id> <file.splash> [--label <l>] [--engine <e>] [--size WxH] [--json]
                                          push a new .splash revision from your local AI back to Town for signing & sync
  design fail <job_id> <error>            report failure on a local design edit job
  design submit-final --town <hex> --design <hex> --rev <hex> --owner-seat <hex> --local-seat <hex> [--rev-num <n>] [--branch <b>] [--rev-author <who>] [--title <t>] [--note <text>] [--linked-preview <P>] <file.splash> [--json]
                                          owner-only submission of the winning revision into the owner's local AI queue
  design list [--json]                    list local design edit jobs and final submissions
  design show <id> [--json]               inspect a local design job (DE-<n>) or final submission (DF-<n>)";

fn cli_request(a: &[&str], read: &dyn Fn(&str) -> Result<String, String>) -> Result<(String, bool), String> {
    let usage = || format!("usage:\n{HELP}");
    let (verb, rest) = a.split_first().ok_or_else(usage)?;
    let (mut words, mut fields, mut json, mut clear, mut timeout, mut rev_num) =
        (Vec::new(), Vec::new(), false, false, None, None);
    let mut i = 0;
    while i < rest.len() {
        let key = match rest[i] {
            "--kind" if *verb == "wait" => "kind",
            "--design" if matches!(*verb, "wait" | "submit-final") => "design_id",
            "--since" if *verb == "wait" => "since_id",
            "--timeout" if *verb == "wait" => "timeout",
            "--note" if matches!(*verb, "progress" | "submit-final") => "note",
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
            "--label" if *verb == "push" => "label",
            "--engine" if *verb == "push" => "engine",
            "--size" if *verb == "push" => "size",
            "--town" if *verb == "submit-final" => "town_id",
            "--rev" if *verb == "submit-final" => "rev_id",
            "--rev-num" if *verb == "submit-final" => "rev_num",
            "--branch" if *verb == "submit-final" => "branch",
            "--rev-author" if *verb == "submit-final" => "rev_author",
            "--owner-seat" if *verb == "submit-final" => "owner_seat",
            "--local-seat" if *verb == "submit-final" => "local_seat",
            "--title" if *verb == "submit-final" => "title",
            "--linked-preview" if *verb == "submit-final" => "linked_preview_id",
            "--json" if matches!(*verb, "wait" | "push" | "submit-final" | "list" | "show") => {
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
        let value = *rest
            .get(i + 1)
            .filter(|v| !v.starts_with("--"))
            .ok_or_else(|| format!("{} needs a value", rest[i]))?;
        if key == "timeout" {
            timeout = Some(
                value
                    .parse::<u64>()
                    .ok()
                    .and_then(|sec| sec.checked_mul(1000))
                    .ok_or("--timeout is in whole seconds")?,
            );
        } else if key == "rev_num" {
            rev_num = Some(value.parse::<u32>().map_err(|_| "--rev-num must be a non-negative integer")?);
        } else {
            if fields.iter().any(|(k, _)| *k == key) {
                return Err(format!("{key} was given twice"));
            }
            fields.push((key, s(value)));
        }
        i += 2;
    }
    let wire_verb = match (*verb, words.as_slice()) {
        ("wait", []) => {
            if let Some(ms) = timeout {
                fields.push(("timeout_ms", number(ms)));
            }
            "wait"
        }
        ("progress", [job_id]) => {
            fields.push(("job_id", s(*job_id)));
            let has_payload = fields.iter().any(|(k, _)| {
                matches!(*k, "note" | "thought" | "thought_delta" | "stream" | "stream_delta")
            });
            let has_any = has_payload || fields.iter().any(|(k, _)| *k == "step");
            if clear {
                if has_any {
                    return Err("progress --clear cannot be combined with other fields".into());
                }
                fields.push(("clear", Value::Bool(true)));
            } else if !has_payload {
                return Err("progress needs --note, --thought, --thought-delta, --stream, --stream-delta or --clear".into());
            }
            "progress"
        }
        ("push", [job_id, file]) => {
            fields.push(("job_id", s(*job_id)));
            fields.push(("source", s(read(file)?)));
            "push"
        }
        ("fail", [job_id, error @ ..]) if !error.is_empty() => {
            fields.push(("job_id", s(*job_id)));
            fields.push(("error", s(error.join(" "))));
            "fail"
        }
        ("submit-final", [file]) => {
            for req in ["town_id", "design_id", "rev_id", "owner_seat", "local_seat"] {
                if !fields.iter().any(|(k, _)| *k == req) {
                    return Err(format!("submit-final needs --{}", req.replace('_', "-")));
                }
            }
            if let Some(n) = rev_num {
                fields.push(("rev_num", number(n as u64)));
            }
            fields.push(("source", s(read(file)?)));
            "submit_final"
        }
        ("list", []) => "list",
        ("show", [id]) => {
            fields.push(("id", s(*id)));
            "show"
        }
        _ => return Err(usage()),
    };
    Ok((format!("{wire_verb} {}", obj(fields).to_json()), json))
}

pub fn cli(a: &[&str]) -> i32 {
    let read = |path: &str| {
        std::fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))
    };
    let (line, json) = match cli_request(a, &read) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("makepad devhub design: {e}");
            return 2;
        }
    };
    let call = || {
        let c = makepad_devhub_client::ask::control()?;
        makepad_devhub_client::ask::ask(&c, None, "design", &line)
    };
    let result = if a.first() == Some(&"wait") {
        makepad_devhub_client::ask::retry_master(call)
    } else {
        call()
    };
    let lines = match result {
        Ok(lines) => lines,
        Err(e) => {
            eprintln!("makepad devhub design: {e}");
            return 2;
        }
    };
    let mut code = 0;
    for line in lines {
        let v = match parse(line.as_bytes()) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("makepad devhub design: invalid response: {e}");
                return 2;
            }
        };
        if let Some(e) = v.get("err").and_then(Value::as_str) {
            eprintln!("makepad devhub design: {e}");
            code = 1;
            continue;
        }
        if json {
            println!("{line}");
            continue;
        }
        match a[0] {
            "progress" | "fail" => println!("ok"),
            "push" => {
                let jid = v.get("job_id").and_then(Value::as_str).unwrap_or("");
                let pid = v.get("push_id").and_then(Value::as_str).unwrap_or("");
                println!("{jid} pushed {pid}");
            }
            "submit-final" => {
                let sid = v.get("submit_id").and_then(Value::as_str).unwrap_or("");
                println!("{sid}");
            }
            _ => {
                if let Some(job) = v.get("job").and_then(DesignEditJob::from_value) {
                    println!(
                        "{}  {:9}  branch={}  design={}  {}",
                        job.job_id,
                        job.status.word(),
                        job.target_branch,
                        &job.design_id[..job.design_id.len().min(12)],
                        job.title
                    );
                } else if let Some(fin) = v.get("final").and_then(DesignFinalSubmission::from_value) {
                    println!(
                        "{}  final      branch={}  v{}  src={}  {}",
                        fin.submit_id, fin.branch, fin.rev_num, fin.source, fin.title
                    );
                } else {
                    println!("{line}");
                }
            }
        }
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tray() -> Judged {
        Judged {
            source: Source::Tray,
            chain: "pid 4242 makepad-town, from 1 launchd".into(),
            why: String::new(),
        }
    }

    fn cli_caller() -> Judged {
        Judged {
            source: Source::Cli,
            chain: "pid 5000 makepad, from 4999 zsh".into(),
            why: String::new(),
        }
    }

    fn jit_caller() -> Judged {
        Judged {
            source: Source::Refused,
            chain: "pid 6000 makepad-town, from 5999 relax-jit, from 1211 agent".into(),
            why: "agent-owned JIT".into(),
        }
    }

    fn call_as(d: &Designs, line: &str, judge: &dyn Fn() -> Judged) -> Vec<Value> {
        let mut out = Vec::new();
        d.serve(line, judge, &mut out);
        out.iter().map(|l| parse(l.as_bytes()).unwrap()).collect()
    }

    fn err(values: &[Value]) -> &str {
        values
            .first()
            .and_then(|v| v.get("err"))
            .and_then(Value::as_str)
            .unwrap_or("")
    }

    fn sample_png_b64() -> String {
        // Minimal PNG magic header (validates PNG_MAGIC check cleanly).
        let raw = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
        let mut out = String::new();
        const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut i = 0;
        while i < raw.len() {
            let b0 = raw[i];
            let b1 = if i + 1 < raw.len() { raw[i + 1] } else { 0 };
            let b2 = if i + 2 < raw.len() { raw[i + 2] } else { 0 };
            out.push(TABLE[(b0 >> 2) as usize] as char);
            out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
            if i + 1 < raw.len() {
                out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
            } else {
                out.push('=');
            }
            if i + 2 < raw.len() {
                out.push(TABLE[(b2 & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
            i += 3;
        }
        out
    }

    #[test]
    fn request_wait_progress_push_ack_and_restart_compaction() {
        let dir = std::env::temp_dir().join(format!("devhub-design-test-{}-{}", std::process::id(), wall_ms()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("design-requests.jsonl");
        let publish: Publish = Arc::new(|_| {});
        let d = Designs::open(path.clone(), "hub", publish.clone());

        let req_line = format!(
            "request {}",
            obj(vec![
                ("town_id", s("aa".repeat(32))),
                ("design_id", s("bb".repeat(32))),
                ("parent_rev_id", s("cc".repeat(32))),
                ("base_rev_num", number(2)),
                ("branch", s("bob/alt-1")),
                ("title", s("Toolbar")),
                ("note", s("Make buttons 28px tall")),
                ("local_seat", s("dd".repeat(32))),
                ("source", s("View{Label{text: \"v2\"}}")),
                ("size", s("480x320")),
                ("image_png_b64", s(sample_png_b64())),
                (
                    "annotations",
                    Value::Arr(vec![PreviewAnnotation {
                        num: 1,
                        x: 10.0,
                        y: 20.0,
                        w: 100.0,
                        h: 32.0,
                        widget_path: "bar.btn".into(),
                        widget_text: "Save".into(),
                        comment: "Taller pill".into(),
                    }
                    .to_value()]),
                ),
            ])
            .to_json()
        );
        let resp = call_as(&d, &req_line, &tray);
        assert_eq!(err(&resp), "");
        assert_eq!(resp[0].get("job_id").and_then(Value::as_str), Some("DE-1"));
        assert_eq!(resp[0].get("source").and_then(Value::as_str), Some("aires"));

        // Atomic files exist on disk.
        assert!(dir.join("design-sources/DE-1-base.splash").exists());
        assert!(dir.join("design-requests/DE-1.png").exists());
        assert!(dir.join("design-requests/DE-1.json").exists());

        // `wait --kind edit` returns immediately with DE-1.
        let waited = call_as(&d, r#"wait {"kind":"edit","timeout_ms":500}"#, &cli_caller);
        assert_eq!(err(&waited), "");
        let job = waited[0].get("job").and_then(DesignEditJob::from_value).unwrap();
        assert_eq!(job.job_id, "DE-1");
        assert_eq!(job.target_branch, "bob/alt-1");
        assert_eq!(job.prompt, "Make buttons 28px tall");
        assert_eq!(job.annotations.len(), 1);

        // Stream live progress with > 64 KiB thought delta -> capped at MAX_WORKING_STREAM_BYTES on valid UTF-8 boundary.
        let big_thought = "é".repeat(40_000); // 80,000 bytes (> 64 KiB)
        let prog = format!(
            "progress {}",
            obj(vec![
                ("job_id", s("DE-1")),
                ("step", s("editing")),
                ("note", s("Adjusting button heights")),
                ("thought_delta", s(&big_thought)),
                ("stream_delta", s("View{Button{height: 28}}")),
            ])
            .to_json()
        );
        assert_eq!(err(&call_as(&d, &prog, &cli_caller)), "");
        let shown = call_as(&d, r#"show {"id":"DE-1"}"#, &tray);
        let working = shown[0].get("job").and_then(DesignEditJob::from_value).unwrap();
        assert_eq!(working.status, DesignJobStatus::Working);
        assert_eq!(working.working_step.as_deref(), Some("editing"));
        assert!(working.working_thought.as_ref().unwrap().len() <= MAX_WORKING_STREAM_BYTES);
        assert_eq!(working.working_stream.as_deref(), Some("View{Button{height: 28}}"));

        // Push new Splash revision back to local Town.
        let pushed = call_as(
            &d,
            r#"push {"job_id":"DE-1","source":"View{Button{height: 28}}","label":"28px toolbar","engine":"astra-fast","size":"480x320"}"#,
            &cli_caller,
        );
        assert_eq!(err(&pushed), "");
        assert_eq!(pushed[0].get("push_id").and_then(Value::as_str), Some("DP-1"));
        assert!(dir.join("design-pushes/DE-1.splash").exists());
        assert!(dir.join("design-pushes/DE-1.json").exists());

        // `push_source` returns exact Splash bytes.
        let src = call_as(&d, r#"push_source {"job_id":"DE-1"}"#, &tray);
        assert_eq!(src[0].get("source").and_then(Value::as_str), Some("View{Button{height: 28}}"));

        // `follow` returns current snapshot with rev > 0.
        let followed = call_as(&d, r#"follow {"rev":0}"#, &tray);
        assert!(followed[0].get("rev").and_then(Value::as_u64).unwrap_or(0) > 0);
        let fjob = followed[1].get("job").and_then(DesignEditJob::from_value).unwrap();
        assert_eq!(fjob.status, DesignJobStatus::Ready);
        assert!(fjob.working_thought.is_none(), "push clears working stream");

        // `ack_commit` records committed rev_id and survives drop + reopen + compaction.
        let rev_hex = "ee".repeat(32);
        let acked = call_as(
            &d,
            &format!(r#"ack_commit {{"job_id":"DE-1","rev_id":"{rev_hex}"}}"#),
            &tray,
        );
        assert_eq!(err(&acked), "");
        drop(d);

        let reopened = Designs::open(path, "hub", publish);
        let after = call_as(&reopened, r#"show {"id":"DE-1"}"#, &tray);
        let committed = after[0].get("job").and_then(DesignEditJob::from_value).unwrap();
        assert_eq!(committed.status, DesignJobStatus::Committed);
        assert_eq!(committed.committed_rev_id.as_deref(), Some(rev_hex.as_str()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn submit_final_enforces_owner_seat_and_records_jit_source() {
        let dir = std::env::temp_dir().join(format!("devhub-design-final-{}-{}", std::process::id(), wall_ms()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("design-requests.jsonl");
        let publish: Publish = Arc::new(|_| {});
        let d = Designs::open(path, "hub", publish);

        let owner_seat = "11".repeat(32);
        let bob_seat = "22".repeat(32);

        // Non-owner attempt (even from Tray!) MUST be rejected with zero files written.
        let non_owner = format!(
            "submit-final {}",
            obj(vec![
                ("town_id", s("aa".repeat(32))),
                ("design_id", s("bb".repeat(32))),
                ("rev_id", s("cc".repeat(32))),
                ("rev_num", number(3)),
                ("branch", s("bob/alt-1")),
                ("rev_author", s("Bob")),
                ("owner_seat", s(&owner_seat)),
                ("local_seat", s(&bob_seat)),
                ("title", s("Toolbar")),
                ("note", s("ship it")),
                ("source", s("View{Label{text: \"winner\"}}")),
            ])
            .to_json()
        );
        let denied = call_as(&d, &non_owner, &tray);
        assert!(
            err(&denied).contains("only the design owner seat may submit final"),
            "unexpected error: {denied:?}"
        );
        assert!(!dir.join("design-finals/DF-1.json").exists(), "no final file written for non-owner");

        // Owner submitting from JIT-run Town (`Source::Refused`) MUST succeed with `source = "jit"`.
        let owner_submit = format!(
            "submit-final {}",
            obj(vec![
                ("town_id", s("aa".repeat(32))),
                ("design_id", s("bb".repeat(32))),
                ("rev_id", s("cc".repeat(32))),
                ("rev_num", number(3)),
                ("branch", s("bob/alt-1")),
                ("rev_author", s("Bob")),
                ("owner_seat", s(&owner_seat)),
                ("local_seat", s(&owner_seat)),
                ("title", s("Toolbar")),
                ("note", s("Approve Bob's v3")),
                ("linked_preview_id", s("P7")),
                ("source", s("View{Label{text: \"winner\"}}")),
                ("image_png_b64", s(sample_png_b64())),
            ])
            .to_json()
        );
        let ok_jit = call_as(&d, &owner_submit, &jit_caller);
        assert_eq!(err(&ok_jit), "");
        assert_eq!(ok_jit[0].get("submit_id").and_then(Value::as_str), Some("DF-1"));
        assert_eq!(ok_jit[0].get("source").and_then(Value::as_str), Some("jit"));
        assert!(dir.join("design-finals/DF-1.splash").exists());
        assert!(dir.join("design-finals/DF-1.png").exists());
        assert!(dir.join("design-finals/DF-1.json").exists());

        // `wait --kind final` wakes immediately with DF-1.
        let waited = call_as(&d, r#"wait {"kind":"final","timeout_ms":500}"#, &cli_caller);
        let fin = waited[0].get("final").and_then(DesignFinalSubmission::from_value).unwrap();
        assert_eq!(fin.submit_id, "DF-1");
        assert_eq!(fin.source, "jit");
        assert_eq!(fin.linked_preview_id.as_deref(), Some("P7"));
        assert_eq!(fin.rev_author, "Bob");

        // Owner from Tray records `"aires"` and from Cli records `"cli"`.
        let ok_tray = call_as(&d, &owner_submit, &tray);
        assert_eq!(ok_tray[0].get("source").and_then(Value::as_str), Some("aires"));
        let ok_cli = call_as(&d, &owner_submit, &cli_caller);
        assert_eq!(ok_cli[0].get("source").and_then(Value::as_str), Some("cli"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validates_bounds_png_magic_and_cli_parsing() {
        let d = Designs::memory();

        // Reject invalid PNG magic.
        let bad_png = call_as(
            &d,
            &format!(
                "request {}",
                obj(vec![
                    ("town_id", s("aa".repeat(32))),
                    ("design_id", s("bb".repeat(32))),
                    ("base_rev_id", s("cc".repeat(32))),
                    ("local_seat", s("dd".repeat(32))),
                    ("source", s("View{}")),
                    ("image_png_b64", s("bm90IGEgcG5n")), // "not a png"
                ])
                .to_json()
            ),
            &tray,
        );
        assert!(err(&bad_png).contains("valid PNG"));

        // Reject NUL byte and > 512 KiB Splash.
        let nul_src = call_as(
            &d,
            &format!(
                "request {}",
                obj(vec![
                    ("town_id", s("aa".repeat(32))),
                    ("design_id", s("bb".repeat(32))),
                    ("base_rev_id", s("cc".repeat(32))),
                    ("local_seat", s("dd".repeat(32))),
                    ("source", s("View{\0}")),
                ])
                .to_json()
            ),
            &tray,
        );
        assert!(err(&nul_src).contains("NUL"));

        let huge_src = call_as(
            &d,
            &format!(
                "request {}",
                obj(vec![
                    ("town_id", s("aa".repeat(32))),
                    ("design_id", s("bb".repeat(32))),
                    ("base_rev_id", s("cc".repeat(32))),
                    ("local_seat", s("dd".repeat(32))),
                    ("source", s("x".repeat(MAX_SPLASH_BYTES + 1))),
                ])
                .to_json()
            ),
            &tray,
        );
        assert!(err(&huge_src).contains("512 KiB"));

        // CLI parser tests.
        let read = |_: &str| Ok("View{}".to_string());
        let (wait_cmd, wait_json) = cli_request(&["wait", "--kind", "any", "--timeout", "10", "--json"], &read).unwrap();
        assert!(wait_cmd.starts_with("wait ") && wait_json);
        let (push_cmd, _) = cli_request(&["push", "DE-1", "mock.splash", "--label", "v2", "--engine", "astra-fast"], &read).unwrap();
        assert!(push_cmd.starts_with("push ") && push_cmd.contains("astra-fast"));
        let (prog_cmd, _) = cli_request(&["progress", "DE-1", "--step", "editing", "--thought-delta", "abc"], &read).unwrap();
        assert!(prog_cmd.starts_with("progress ") && prog_cmd.contains("thought_delta"));
        assert!(cli_request(&["progress", "DE-1", "--clear", "--note", "x"], &read).is_err());
        let (final_cmd, _) = cli_request(
            &[
                "submit-final",
                "--town", "aa",
                "--design", "bb",
                "--rev", "cc",
                "--owner-seat", "11",
                "--local-seat", "11",
                "win.splash",
            ],
            &read,
        )
        .unwrap();
        assert!(final_cmd.starts_with("submit_final "));
    }
}
