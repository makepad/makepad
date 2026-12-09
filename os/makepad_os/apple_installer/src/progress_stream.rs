#![forbid(unsafe_code)]
#![cfg_attr(not(target_os = "macos"), allow(dead_code))]
//! Live progress streaming between the elevated installer helper and the desktop UI.
//!
//! The root helper writes newline-delimited JSON progress frames to stdout while
//! running long operations (`diskutil apfs resizeContainer`, Recovery staging,
//! `bless`). The parent reads the Authorization Services duplex pipe line by line,
//! forwarding progress frames immediately and reserving the final JSON line for
//! `{"result": ...}` or `{"error": ...}`.

use crate::{CancelFlag, InstallerError, ProgressEvent, Result};
use makepad_strict_json::{obj, parse, s, Value};
use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// Emits one flushed JSON progress frame to stdout for the parent UI.
pub(crate) fn emit(percent: u8, phase: &str, detail: &str) {
    let mut fields = vec![
        ("phase", s(phase)),
        ("percent", Value::Int(i64::from(percent.min(100)))),
    ];
    if !detail.is_empty() && detail != phase {
        fields.push(("detail", s(detail)));
    }
    let line = obj(fields).to_json();
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

/// Parses one JSON progress line emitted by [`emit`] (ignoring final result/error frames).
pub(crate) fn parse_line(line: &str) -> Option<ProgressEvent> {
    let trimmed = line.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let value = parse(trimmed.as_bytes()).ok()?;
    let phase = value.get("phase")?.as_str()?.to_owned();
    let percent = value
        .get("percent")
        .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))?
        .min(100) as u8;
    let detail = value
        .get("detail")
        .and_then(Value::as_str)
        .unwrap_or(&phase)
        .to_owned();
    Some(ProgressEvent { phase, percent, detail, simulated: false })
}

/// Extracts the last `NN%` or `NN.N%` progress value from a `diskutil` output chunk.
fn last_percent(text: &str) -> Option<u8> {
    let mut best = None;
    let bytes = text.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b != b'%' || idx == 0 {
            continue;
        }
        let mut start = idx;
        let mut saw_dot = false;
        while start > 0 {
            let prev = bytes[start - 1];
            if prev.is_ascii_digit() {
                start -= 1;
            } else if prev == b'.' && !saw_dot && start >= 2 && bytes[start - 2].is_ascii_digit() {
                saw_dot = true;
                start -= 1;
            } else {
                break;
            }
        }
        if start < idx {
            if let Ok(v) = text[start..idx].parse::<f64>() {
                if (0.0..=100.0).contains(&v) {
                    best = Some(v.round() as u8);
                }
            }
        }
    }
    best
}

fn phase_for_diskutil(text: &str, fallback: &str) -> String {
    let lower = text.to_ascii_lowercase();
    if lower.contains("checking") || lower.contains("verifying") || lower.contains("fsck") {
        "Checking Macintosh HD filesystem".into()
    } else if lower.contains("shrinking") || lower.contains("relocat") || lower.contains("aligning") {
        "Shrinking Macintosh HD".into()
    } else if lower.contains("creating") || lower.contains("formatting") || lower.contains("mounting") {
        "Creating MakepadOS partitions".into()
    } else if lower.contains("finished") {
        "Finishing partition layout".into()
    } else {
        fallback.into()
    }
}

fn map_percent(raw: u8, start: u8, end: u8) -> u8 {
    if end <= start {
        return start.min(100);
    }
    let span = u16::from(end - start);
    start + ((u16::from(raw.min(100)) * span) / 100) as u8
}

/// Parses one `\r`/`\n`-delimited chunk from `diskutil` into `(optional mapped percent, phase, detail)`.
pub(crate) fn parse_diskutil_chunk(
    chunk: &str,
    start: u8,
    end: u8,
    current_phase: &str,
) -> Option<(Option<u8>, String, String)> {
    let clean: String = chunk
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let trimmed = clean.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mapped = last_percent(trimmed).map(|p| map_percent(p, start, end));
    let phase = phase_for_diskutil(trimmed, current_phase);
    let detail = if trimmed.starts_with('[') && trimmed.ends_with(']') {
        match last_percent(trimmed) {
            Some(p) => format!("{phase} ({p}%)"),
            None => phase.clone(),
        }
    } else {
        trimmed.to_owned()
    };
    Some((mapped, phase, detail))
}

fn format_elapsed(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m {:02}s", secs / 60, secs % 60)
    }
}

/// Smoothly nudges sub-progress during silent `diskutil` stretches (capped strictly below `end`).
fn heartbeat_percent(elapsed_secs: u64, start: u8, end: u8) -> u8 {
    let ceiling = end.saturating_sub(2);
    if ceiling <= start {
        return start;
    }
    let span = u64::from(ceiling - start);
    let delta = (span * elapsed_secs) / (elapsed_secs + 150);
    start.saturating_add(delta as u8).min(ceiling)
}

/// Runs `/usr/sbin/diskutil` while streaming parsed output, elapsed-time heartbeats,
/// and responsive cancellation (`SIGINT` to `diskutil`, then `SIGKILL` after 5 s).
pub(crate) fn run_diskutil_streaming(
    args: &[&str],
    start: u8,
    end: u8,
    default_phase: &str,
    cancel: &CancelFlag,
) -> Result<()> {
    emit(
        start,
        default_phase,
        "Starting macOS APFS check (macOS may pause disk writes & UI for 1–3 min — do not reboot)…",
    );
    let mut child = Command::new("/usr/sbin/diskutil")
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let pid = child.id();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (tx, rx) = mpsc::channel::<String>();
    let out_thread = thread::spawn(move || {
        let mut full = Vec::new();
        if let Some(mut reader) = stdout {
            let mut buf = [0u8; 512];
            let mut cur = Vec::new();
            while let Ok(n) = reader.read(&mut buf) {
                if n == 0 {
                    break;
                }
                full.extend_from_slice(&buf[..n]);
                for &b in &buf[..n] {
                    if b == b'\n' || b == b'\r' {
                        if !cur.is_empty() {
                            let _ = tx.send(String::from_utf8_lossy(&cur).into_owned());
                            cur.clear();
                        }
                    } else if cur.len() < 512 {
                        cur.push(b);
                    }
                }
            }
            if !cur.is_empty() {
                let _ = tx.send(String::from_utf8_lossy(&cur).into_owned());
            }
        }
        String::from_utf8_lossy(&full).into_owned()
    });
    let err_thread = thread::spawn(move || {
        let mut text = String::new();
        if let Some(mut reader) = stderr {
            let _ = reader.read_to_string(&mut text);
        }
        text
    });

    let started = Instant::now();
    let mut last_beat = Instant::now();
    let mut cancelled_at: Option<Instant> = None;
    let mut phase = default_phase.to_owned();
    let mut last_detail = "Checking APFS container & relocating blocks".to_owned();
    let mut percent = start;
    loop {
        if cancelled_at.is_none() && cancel.is_cancelled() {
            cancelled_at = Some(Instant::now());
            emit(percent, "Cancelling…", "Stopping diskutil cleanly and releasing APFS container");
            let _ = Command::new("/bin/kill")
                .env_clear()
                .args(["-INT", &pid.to_string()])
                .status();
        } else if let Some(at) = cancelled_at {
            if at.elapsed() >= Duration::from_secs(5) {
                let _ = child.kill();
                break;
            }
        }
        match rx.recv_timeout(Duration::from_millis(400)) {
            Ok(chunk) => {
                if cancelled_at.is_none() {
                    if let Some((mapped, next_phase, detail)) = parse_diskutil_chunk(&chunk, start, end, &phase) {
                        phase = next_phase;
                        last_detail = detail;
                        if let Some(p) = mapped {
                            percent = percent.max(p);
                        }
                        let elapsed = format_elapsed(started.elapsed().as_secs());
                        emit(percent, &phase, &format!("{last_detail} ({elapsed} elapsed)"));
                        last_beat = Instant::now();
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if cancelled_at.is_none() && last_beat.elapsed() >= Duration::from_secs(2) {
                    let secs = started.elapsed().as_secs();
                    percent = percent.max(heartbeat_percent(secs, start, end));
                    let elapsed = format_elapsed(secs);
                    emit(percent, &phase, &format!("{last_detail} ({elapsed} elapsed)"));
                    last_beat = Instant::now();
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    let status = child.wait()?;
    let out_text = out_thread.join().unwrap_or_default();
    let err_text = err_thread.join().unwrap_or_default();
    if cancelled_at.is_some() {
        return Err(InstallerError::Cancelled);
    }
    if !status.success() {
        return Err(InstallerError::ToolFailed {
            tool: "diskutil",
            detail: format!("{} {}", out_text.trim(), err_text.trim()),
        });
    }
    emit(end, &phase, "Partition resize complete");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_progress_frames_and_ignores_result_frames() {
        let ev = parse_line(r#"{"phase":"Shrinking Macintosh HD","percent":42,"detail":"Moving blocks (1m 05s)"}"#)
            .expect("progress frame");
        assert_eq!(ev.percent, 42);
        assert_eq!(ev.phase, "Shrinking Macintosh HD");
        assert_eq!(ev.detail, "Moving blocks (1m 05s)");
        assert!(!ev.simulated);

        let minimal = parse_line(r#"{"phase":"validated","percent":25}"#).expect("legacy progress frame");
        assert_eq!(minimal.percent, 25);
        assert_eq!(minimal.detail, "validated");

        assert!(parse_line(r#"{"result":"abc/def"}"#).is_none());
        assert!(parse_line(r#"{"error":"boom"}"#).is_none());
        assert!(parse_line("not json").is_none());
    }

    #[test]
    fn parses_diskutil_resize_progress_and_heartbeat() {
        let (p1, ph1, _) = parse_diskutil_chunk("Checking container disk3", 25, 68, "Shrinking Macintosh HD").unwrap();
        assert_eq!(p1, None);
        assert_eq!(ph1, "Checking Macintosh HD filesystem");

        let (p2, ph2, d2) =
            parse_diskutil_chunk("[ / 0%..10%..20%..30%..40%..50% ]", 25, 68, &ph1).unwrap();
        assert_eq!(p2, Some(46));
        assert_eq!(ph2, ph1);
        assert!(d2.contains("50%"));

        let (p3, ph3, _) =
            parse_diskutil_chunk("Creating new APFS Container: 100%", 25, 68, &ph2).unwrap();
        assert_eq!(p3, Some(68));
        assert_eq!(ph3, "Creating MakepadOS partitions");

        assert_eq!(heartbeat_percent(0, 25, 68), 25);
        assert!(heartbeat_percent(120, 25, 68) > 35);
        assert!(heartbeat_percent(10_000, 25, 68) <= 66);
    }
}
