//! 5-tool bounded coding loop executor and Qwen4 tool-call / completion parser.
//!
//! Supported tools (all guarded by [`FileLeash`]):
//! 1. `read_file` — line-sliced file read with safe UTF-8 byte cap.
//! 2. `edit_file` — exact unique target replacement (fails cleanly on missing or ambiguous match).
//! 3. `search_text` — deterministic worktree-scoped substring search (skips `.git`/`target`).
//! 4. `list_files` — deterministic worktree-scoped directory listing (skips `.git`/`target`).
//! 5. `run_check` — executes the task's configured check command via [`CheckRunner`].

use crate::leash::{FileLeash, LeashError};
use crate::task::{truncate_middle, CheckOutput, FileEdit};
use makepad_strict_json::{self as json, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const DEFAULT_READ_MAX_BYTES: usize = 32 * 1024;
pub const DEFAULT_SEARCH_MAX_MATCHES: usize = 100;
pub const DEFAULT_LIST_MAX_ENTRIES: usize = 200;
pub const DEFAULT_CHECK_DIAG_CHARS: usize = 4096;

/// Trait abstracting verification command execution for deterministic testing.
pub trait CheckRunner: Send + Sync {
    fn run(&self, worktree_root: &Path, command: &[String]) -> Result<CheckOutput, String>;
}

/// Default process-backed [`CheckRunner`] using `std::process::Command`.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessCheckRunner;

impl CheckRunner for ProcessCheckRunner {
    fn run(&self, worktree_root: &Path, command: &[String]) -> Result<CheckOutput, String> {
        let Some((program, args)) = command.split_first() else {
            return Err("check_command is empty".to_string());
        };
        let output = Command::new(program)
            .args(args)
            .current_dir(worktree_root)
            .output()
            .map_err(|e| format!("failed to spawn check command '{program}': {e}"))?;
        Ok(CheckOutput {
            passed: output.status.success(),
            exit_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            command: command.to_vec(),
        })
    }
}

/// Parsed invocation of one of the 5 coding tools.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolCall {
    pub name: String,
    pub arguments: Value,
}

impl ToolCall {
    pub fn new(name: impl Into<String>, arguments: Value) -> Self {
        Self {
            name: name.into(),
            arguments,
        }
    }
}

/// Result of dispatching one tool call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolDispatchResult {
    pub tool: String,
    pub ok: bool,
    pub output: String,
    pub leash_violation: Option<LeashError>,
    pub edit: Option<FileEdit>,
    pub check_output: Option<CheckOutput>,
}

/// Parsed action from one assistant turn.
#[derive(Clone, Debug, PartialEq)]
pub enum ModelAction {
    ToolCalls(Vec<ToolCall>),
    Done { summary: String },
    HandBack { reason: String },
    Message(String),
}

/// Bounded 5-tool executor pinned to one task's [`FileLeash`].
pub struct ToolExecutor<'a> {
    leash: &'a FileLeash,
    check_command: Option<&'a [String]>,
    check_runner: &'a dyn CheckRunner,
}

impl<'a> ToolExecutor<'a> {
    pub fn new(
        leash: &'a FileLeash,
        check_command: Option<&'a [String]>,
        check_runner: &'a dyn CheckRunner,
    ) -> Self {
        Self {
            leash,
            check_command,
            check_runner,
        }
    }

    pub fn dispatch(&self, call: &ToolCall) -> ToolDispatchResult {
        match call.name.trim() {
            "read_file" => self.tool_read_file(&call.arguments),
            "edit_file" => self.tool_edit_file(&call.arguments),
            "search_text" | "search_files" => self.tool_search_text(&call.arguments),
            "list_files" => self.tool_list_files(&call.arguments),
            "run_check" | "run_oracle" => self.tool_run_check(),
            other => ToolDispatchResult {
                tool: other.to_string(),
                ok: false,
                output: format!(
                    "unknown tool '{other}' (allowed: read_file, edit_file, search_text, list_files, run_check)"
                ),
                leash_violation: None,
                edit: None,
                check_output: None,
            },
        }
    }

    fn tool_read_file(&self, args: &Value) -> ToolDispatchResult {
        let Some(raw_path) = args.get("path").and_then(Value::as_str).map(str::trim) else {
            return err_result("read_file", "missing string argument 'path'", None);
        };
        let resolved = match self.leash.resolve_read(raw_path) {
            Ok(p) => p,
            Err(e) => return err_result("read_file", e.to_string(), Some(e)),
        };
        let content = match std::fs::read_to_string(&resolved.absolute) {
            Ok(s) => s,
            Err(e) => {
                return err_result(
                    "read_file",
                    format!("failed to read '{}': {e}", resolved.relative.display()),
                    None,
                )
            }
        };

        let start_line = args
            .get("start_line")
            .and_then(Value::as_u64)
            .map(|n| (n as usize).max(1))
            .unwrap_or(1);
        let end_line = args
            .get("end_line")
            .and_then(Value::as_u64)
            .map(|n| n as usize);
        let max_bytes = args
            .get("max_bytes")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_READ_MAX_BYTES);

        let lines: Vec<&str> = content.lines().collect();
        let total_lines = lines.len();
        if total_lines == 0 {
            return ok_result(
                "read_file",
                format!("file '{}' is empty (0 lines)", resolved.relative.display()),
            );
        }
        if start_line > total_lines {
            return ok_result(
                "read_file",
                format!(
                    "file '{}' has {total_lines} lines; requested start_line {start_line} is past EOF",
                    resolved.relative.display()
                ),
            );
        }
        let effective_end = end_line
            .map(|e| e.clamp(start_line, total_lines))
            .unwrap_or(total_lines);

        let mut body = String::new();
        let mut last_line_included = start_line.saturating_sub(1);
        let mut truncated = false;
        for line_no in start_line..=effective_end {
            let formatted = format!("{line_no}: {}\n", lines[line_no - 1]);
            if body.len() + formatted.len() > max_bytes {
                if body.is_empty() {
                    let prefix = take_utf8_prefix(&formatted, max_bytes);
                    body.push_str(prefix);
                    if !body.ends_with('\n') {
                        body.push('\n');
                    }
                    last_line_included = line_no;
                }
                truncated = true;
                break;
            }
            body.push_str(&formatted);
            last_line_included = line_no;
        }

        let mut header = format!(
            "file '{}' lines {}-{} of {}",
            resolved.relative.display(),
            start_line,
            last_line_included.max(start_line),
            total_lines
        );
        if truncated {
            header.push_str(&format!(" (truncated at {max_bytes} bytes; request next slice from start_line={})", last_line_included + 1));
        }
        header.push('\n');
        header.push_str(&body);
        ok_result("read_file", header)
    }

    fn tool_edit_file(&self, args: &Value) -> ToolDispatchResult {
        let Some(raw_path) = args.get("path").and_then(Value::as_str).map(str::trim) else {
            return err_result("edit_file", "missing string argument 'path'", None);
        };
        let Some(target) = args.get("target").and_then(Value::as_str) else {
            return err_result("edit_file", "missing string argument 'target'", None);
        };
        let Some(replacement) = args.get("replacement").and_then(Value::as_str) else {
            return err_result("edit_file", "missing string argument 'replacement'", None);
        };
        if target.is_empty() {
            return err_result(
                "edit_file",
                "argument 'target' must be non-empty for exact replacement",
                None,
            );
        }

        let resolved = match self.leash.resolve_write(raw_path) {
            Ok(p) => p,
            Err(e) => return err_result("edit_file", e.to_string(), Some(e)),
        };

        let existing = match std::fs::read_to_string(&resolved.absolute) {
            Ok(s) => s,
            Err(e) => {
                return err_result(
                    "edit_file",
                    format!("failed to read '{}': {e}", resolved.relative.display()),
                    None,
                )
            }
        };

        let match_count = existing.matches(target).count();
        if match_count == 0 {
            return err_result(
                "edit_file",
                format!(
                    "target text not found in '{}'; read the file and supply an exact snippet",
                    resolved.relative.display()
                ),
                None,
            );
        }
        if match_count > 1 {
            return err_result(
                "edit_file",
                format!(
                    "target text is ambiguous in '{}' (matched {match_count} occurrences); include more surrounding context",
                    resolved.relative.display()
                ),
                None,
            );
        }

        let updated = existing.replacen(target, replacement, 1);
        if let Err(e) = std::fs::write(&resolved.absolute, &updated) {
            return err_result(
                "edit_file",
                format!("failed to write '{}': {e}", resolved.relative.display()),
                None,
            );
        }

        let edit = FileEdit {
            path: resolved.relative.clone(),
            bytes_before: existing.len(),
            bytes_after: updated.len(),
        };
        ToolDispatchResult {
            tool: "edit_file".to_string(),
            ok: true,
            output: format!(
                "edited '{}' ({} -> {} bytes)",
                resolved.relative.display(),
                existing.len(),
                updated.len()
            ),
            leash_violation: None,
            edit: Some(edit),
            check_output: None,
        }
    }

    fn tool_search_text(&self, args: &Value) -> ToolDispatchResult {
        let Some(query) = args.get("query").and_then(Value::as_str) else {
            return err_result("search_text", "missing string argument 'query'", None);
        };
        if query.is_empty() {
            return err_result("search_text", "argument 'query' must be non-empty", None);
        }
        let scope_arg = args.get("path").and_then(Value::as_str).map(Path::new);
        let scope = match self.leash.resolve_dir(scope_arg) {
            Ok(p) => p,
            Err(e) => return err_result("search_text", e.to_string(), Some(e)),
        };
        let max_matches = args
            .get("max_matches")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_SEARCH_MAX_MATCHES);

        let mut matches = Vec::new();
        let mut truncated = false;
        let mut visited = HashSet::new();

        if scope.absolute.is_file() {
            search_file(&scope.absolute, &scope.relative, query, max_matches, &mut matches, &mut truncated);
        } else if scope.absolute.is_dir() {
            visited.insert(scope.absolute.clone());
            search_dir_recursive(
                self.leash,
                &scope.absolute,
                query,
                max_matches,
                &mut visited,
                &mut matches,
                &mut truncated,
            );
        } else {
            return err_result(
                "search_text",
                format!("search path '{}' does not exist", scope.relative.display()),
                None,
            );
        }

        if matches.is_empty() {
            return ok_result("search_text", format!("no matches for {:?}", query));
        }
        let mut out = matches.join("\n");
        if truncated {
            out.push_str(&format!("\n... truncated at {max_matches} matches"));
        }
        ok_result("search_text", out)
    }

    fn tool_list_files(&self, args: &Value) -> ToolDispatchResult {
        let scope_arg = args.get("path").and_then(Value::as_str).map(Path::new);
        let scope = match self.leash.resolve_dir(scope_arg) {
            Ok(p) => p,
            Err(e) => return err_result("list_files", e.to_string(), Some(e)),
        };
        if !scope.absolute.is_dir() {
            return err_result(
                "list_files",
                format!("'{}' is not a directory", scope.relative.display()),
                None,
            );
        }
        let recursive = args
            .get("recursive")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let max_entries = args
            .get("max_entries")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_LIST_MAX_ENTRIES);

        let mut items = Vec::new();
        let mut truncated = false;
        let mut visited = HashSet::new();
        visited.insert(scope.absolute.clone());

        list_dir(
            self.leash,
            &scope.absolute,
            recursive,
            max_entries,
            &mut visited,
            &mut items,
            &mut truncated,
        );

        if items.is_empty() {
            return ok_result("list_files", "(empty directory)".to_string());
        }
        let mut out = items.join("\n");
        if truncated {
            out.push_str(&format!("\n... truncated at {max_entries} entries"));
        }
        ok_result("list_files", out)
    }

    fn tool_run_check(&self) -> ToolDispatchResult {
        let Some(cmd) = self.check_command else {
            return ok_result("run_check", "no check_command configured for this task".to_string());
        };
        match self.check_runner.run(self.leash.worktree_root(), cmd) {
            Ok(output) => {
                let text = if output.passed {
                    let stdout = output.stdout.trim();
                    if stdout.is_empty() {
                        format!("check passed: `{}`", output.command.join(" "))
                    } else {
                        format!(
                            "check passed: `{}`\n{}",
                            output.command.join(" "),
                            truncate_middle(stdout, DEFAULT_CHECK_DIAG_CHARS / 2)
                        )
                    }
                } else {
                    output.concise_diagnostics(DEFAULT_CHECK_DIAG_CHARS)
                };
                ToolDispatchResult {
                    tool: "run_check".to_string(),
                    ok: output.passed,
                    output: text,
                    leash_violation: None,
                    edit: None,
                    check_output: Some(output),
                }
            }
            Err(err) => err_result("run_check", err, None),
        }
    }
}

fn should_skip_dir_name(name: &std::ffi::OsStr) -> bool {
    name == ".git" || name == "target"
}

fn sorted_dir_entries(dir: &Path) -> Vec<std::fs::DirEntry> {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut entries: Vec<_> = read_dir.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());
    entries
}

fn search_dir_recursive(
    leash: &FileLeash,
    dir: &Path,
    query: &str,
    max_matches: usize,
    visited: &mut HashSet<PathBuf>,
    matches: &mut Vec<String>,
    truncated: &mut bool,
) {
    if *truncated {
        return;
    }
    for entry in sorted_dir_entries(dir) {
        if *truncated {
            return;
        }
        let name = entry.file_name();
        if should_skip_dir_name(&name) {
            continue;
        }
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            let Ok(verified) = leash.verify_walk_entry(&path) else {
                continue;
            };
            if verified.absolute.is_dir() {
                if visited.insert(verified.absolute.clone()) {
                    search_dir_recursive(
                        leash,
                        &verified.absolute,
                        query,
                        max_matches,
                        visited,
                        matches,
                        truncated,
                    );
                }
            } else if verified.absolute.is_file() {
                search_file(
                    &verified.absolute,
                    &verified.relative,
                    query,
                    max_matches,
                    matches,
                    truncated,
                );
            }
        } else if file_type.is_dir() {
            if let Ok(canon) = std::fs::canonicalize(&path) {
                if canon.starts_with(leash.worktree_root()) && visited.insert(canon.clone()) {
                    search_dir_recursive(
                        leash,
                        &canon,
                        query,
                        max_matches,
                        visited,
                        matches,
                        truncated,
                    );
                }
            }
        } else if file_type.is_file() {
            let rel = path
                .strip_prefix(leash.worktree_root())
                .unwrap_or(&path)
                .to_path_buf();
            search_file(&path, &rel, query, max_matches, matches, truncated);
        }
    }
}

fn search_file(
    path: &Path,
    relative: &Path,
    query: &str,
    max_matches: usize,
    matches: &mut Vec<String>,
    truncated: &mut bool,
) {
    let Ok(bytes) = std::fs::read(path) else {
        return;
    };
    if bytes.contains(&0) {
        return;
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return;
    };
    let rel_str = display_posix(relative);
    for (idx, line) in text.lines().enumerate() {
        if line.contains(query) {
            if matches.len() >= max_matches {
                *truncated = true;
                return;
            }
            matches.push(format!("{rel_str}:{}: {}", idx + 1, line.trim_end()));
        }
    }
}

fn list_dir(
    leash: &FileLeash,
    dir: &Path,
    recursive: bool,
    max_entries: usize,
    visited: &mut HashSet<PathBuf>,
    items: &mut Vec<String>,
    truncated: &mut bool,
) {
    if *truncated {
        return;
    }
    for entry in sorted_dir_entries(dir) {
        if *truncated {
            return;
        }
        let name = entry.file_name();
        if should_skip_dir_name(&name) {
            continue;
        }
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let (is_dir, target_abs, rel_display) = if file_type.is_symlink() {
            let Ok(verified) = leash.verify_walk_entry(&path) else {
                continue;
            };
            let rel = path
                .strip_prefix(leash.worktree_root())
                .unwrap_or(&verified.relative);
            (
                verified.absolute.is_dir(),
                verified.absolute,
                display_posix(rel),
            )
        } else {
            let rel = path.strip_prefix(leash.worktree_root()).unwrap_or(&path);
            (file_type.is_dir(), path.clone(), display_posix(rel))
        };

        if items.len() >= max_entries {
            *truncated = true;
            return;
        }
        if is_dir {
            items.push(format!("{rel_display}/"));
            if recursive && visited.insert(target_abs.clone()) {
                list_dir(
                    leash,
                    &target_abs,
                    true,
                    max_entries,
                    visited,
                    items,
                    truncated,
                );
            }
        } else {
            items.push(rel_display);
        }
    }
}

fn display_posix(path: &Path) -> String {
    path.display().to_string().replace('\\', "/")
}

fn take_utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn ok_result(tool: &str, output: impl Into<String>) -> ToolDispatchResult {
    ToolDispatchResult {
        tool: tool.to_string(),
        ok: true,
        output: output.into(),
        leash_violation: None,
        edit: None,
        check_output: None,
    }
}

fn err_result(
    tool: &str,
    output: impl Into<String>,
    leash_violation: Option<LeashError>,
) -> ToolDispatchResult {
    ToolDispatchResult {
        tool: tool.to_string(),
        ok: false,
        output: output.into(),
        leash_violation,
        edit: None,
        check_output: None,
    }
}

// ---------------------------------------------------------------------------
// Qwen4 / Model Output Parsing
// ---------------------------------------------------------------------------

/// Strips `<think>...</think>` reasoning blocks from raw model output.
pub fn strip_think_blocks(raw: &str) -> String {
    let mut rest = raw;
    let mut out = String::with_capacity(raw.len());
    loop {
        if let Some(open) = rest.find("<think>") {
            out.push_str(&rest[..open]);
            let after_open = &rest[open + "<think>".len()..];
            if let Some(close) = after_open.find("</think>") {
                rest = &after_open[close + "</think>".len()..];
            } else {
                // Unclosed think block: treat remainder as hidden thought.
                break;
            }
        } else if let Some(close) = rest.find("</think>") {
            // Template-opened think block without leading `<think>` tag.
            rest = &rest[close + "</think>".len()..];
        } else {
            out.push_str(rest);
            break;
        }
    }
    out.trim().to_string()
}

/// Parses a model turn into structured tool calls, `DONE:`, `HAND BACK:`, or
/// plain assistant prose.
pub fn parse_model_action(raw_text: &str, structured_calls: &[ToolCall]) -> ModelAction {
    if !structured_calls.is_empty() {
        return ModelAction::ToolCalls(structured_calls.to_vec());
    }

    let visible = strip_think_blocks(raw_text);
    if visible.is_empty() {
        return ModelAction::Message(String::new());
    }

    // Explicit `HAND BACK:` outside code blocks always takes immediate precedence.
    if let Some(reason) = extract_directive_outside_fences(&visible, "HAND BACK:") {
        return ModelAction::HandBack { reason };
    }

    // 1. Qwen `<tool_call>...</tool_call>` XML tags.
    let mut calls = extract_xml_tool_calls(&visible);
    // 2. Markdown fenced JSON blocks (```json, ```tool, or bare ```).
    if calls.is_empty() {
        calls = extract_fenced_tool_calls(&visible);
    }
    // 3. Bare raw JSON object or array.
    if calls.is_empty() && (visible.starts_with('{') || visible.starts_with('[')) {
        if let Ok(value) = json::parse_depth(visible.as_bytes(), json::TOOL_JSON_DEPTH) {
            extract_calls_from_value(&value, &mut calls);
        }
    }
    if !calls.is_empty() {
        return ModelAction::ToolCalls(calls);
    }

    // Explicit `DONE:` completion marker.
    if let Some(summary) = extract_directive_outside_fences(&visible, "DONE:") {
        return ModelAction::Done { summary };
    }

    ModelAction::Message(visible)
}

fn extract_directive_outside_fences(text: &str, directive: &str) -> Option<String> {
    let mut in_fence = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if trimmed.len() >= directive.len()
            && trimmed[..directive.len()].eq_ignore_ascii_case(directive)
        {
            let rest = trimmed[directive.len()..].trim();
            return Some(if rest.is_empty() {
                directive.trim_end_matches(':').to_string()
            } else {
                rest.to_string()
            });
        }
    }
    None
}

fn extract_xml_tool_calls(text: &str) -> Vec<ToolCall> {
    let mut calls = Vec::new();
    let mut rest = text;
    while let Some(open) = rest.find("<tool_call>") {
        let after_open = &rest[open + "<tool_call>".len()..];
        let Some(close) = after_open.find("</tool_call>") else {
            break;
        };
        let payload = after_open[..close].trim();
        if let Ok(value) = json::parse_depth(payload.as_bytes(), json::TOOL_JSON_DEPTH) {
            extract_calls_from_value(&value, &mut calls);
        }
        rest = &after_open[close + "</tool_call>".len()..];
    }
    calls
}

fn extract_fenced_tool_calls(text: &str) -> Vec<ToolCall> {
    let mut calls = Vec::new();
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        let Some(tag) = trimmed.strip_prefix("```") else {
            continue;
        };
        let tag = tag.trim().to_ascii_lowercase();
        let mut block = String::new();
        for inner in lines.by_ref() {
            if inner.trim().starts_with("```") {
                break;
            }
            block.push_str(inner);
            block.push('\n');
        }
        if !(tag.is_empty() || tag == "json" || tag == "tool" || tag == "tool_call") {
            continue;
        }
        let payload = block.trim();
        if payload.is_empty() {
            continue;
        }
        if let Ok(value) = json::parse_depth(payload.as_bytes(), json::TOOL_JSON_DEPTH) {
            extract_calls_from_value(&value, &mut calls);
        }
    }
    calls
}

fn extract_calls_from_value(value: &Value, out: &mut Vec<ToolCall>) {
    match value {
        Value::Arr(items) => {
            for item in items {
                extract_calls_from_value(item, out);
            }
        }
        Value::Obj(pairs) => {
            if let Some(Value::Arr(items)) = value.get("tool_calls") {
                for item in items {
                    extract_calls_from_value(item, out);
                }
                return;
            }
            let name = value
                .get("tool")
                .or_else(|| value.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let Some(name) = name else {
                return;
            };
            let arguments = if let Some(raw_args) =
                value.get("arguments").or_else(|| value.get("args"))
            {
                match raw_args {
                    Value::Str(encoded) => {
                        json::parse_depth(encoded.as_bytes(), json::TOOL_JSON_DEPTH)
                            .unwrap_or_else(|_| Value::Obj(Vec::new()))
                    }
                    other => other.clone(),
                }
            } else {
                // Accept flat tool objects like `{"tool": "read_file", "path": "src/lib.rs"}`.
                let flat: Vec<(String, Value)> = pairs
                    .iter()
                    .filter(|(k, _)| k != "tool" && k != "name")
                    .cloned()
                    .collect();
                Value::Obj(flat)
            };
            out.push(ToolCall {
                name: name.to_string(),
                arguments,
            });
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempWorktree {
        path: PathBuf,
    }

    impl TempWorktree {
        fn new(label: &str) -> Self {
            let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "makepad_swarm_tools_{label}_{}_{}",
                std::process::id(),
                seq
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempWorktree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    struct StubCheckRunner {
        passed: bool,
        stdout: String,
        stderr: String,
    }

    impl CheckRunner for StubCheckRunner {
        fn run(&self, _worktree_root: &Path, command: &[String]) -> Result<CheckOutput, String> {
            Ok(CheckOutput {
                passed: self.passed,
                exit_code: Some(if self.passed { 0 } else { 1 }),
                stdout: self.stdout.clone(),
                stderr: self.stderr.clone(),
                command: command.to_vec(),
            })
        }
    }

    #[test]
    fn read_file_slices_lines_and_caps_bytes() {
        let wt = TempWorktree::new("read");
        std::fs::write(wt.path.join("notes.txt"), "alpha\nbeta\ngamma\ndelta\n").unwrap();
        let leash = FileLeash::new(&wt.path, &[PathBuf::from("notes.txt")]).unwrap();
        let runner = StubCheckRunner {
            passed: true,
            stdout: String::new(),
            stderr: String::new(),
        };
        let exec = ToolExecutor::new(&leash, None, &runner);

        let res = exec.dispatch(&ToolCall::new(
            "read_file",
            json::obj(vec![
                ("path", json::s("notes.txt")),
                ("start_line", Value::Int(2)),
                ("end_line", Value::Int(3)),
            ]),
        ));
        assert!(res.ok);
        assert!(res.output.contains("2: beta"));
        assert!(res.output.contains("3: gamma"));
        assert!(!res.output.contains("1: alpha"));
        assert!(!res.output.contains("4: delta"));

        let capped = exec.dispatch(&ToolCall::new(
            "read_file",
            json::obj(vec![
                ("path", json::s("notes.txt")),
                ("max_bytes", Value::Int(16)),
            ]),
        ));
        assert!(capped.ok);
        assert!(capped.output.contains("truncated"));
    }

    #[test]
    fn edit_file_enforces_unique_match_and_leash() {
        let wt = TempWorktree::new("edit");
        std::fs::create_dir_all(wt.path.join("src")).unwrap();
        let file = wt.path.join("src/lib.rs");
        let locked = wt.path.join("src/locked.rs");
        std::fs::write(&file, "fn one() -> i32 { 1 }\nfn dup() {}\nfn dup() {}\n").unwrap();
        std::fs::write(&locked, "fn keep() {}\n").unwrap();

        let leash = FileLeash::new(&wt.path, &[PathBuf::from("src/lib.rs")]).unwrap();
        let runner = StubCheckRunner {
            passed: true,
            stdout: String::new(),
            stderr: String::new(),
        };
        let exec = ToolExecutor::new(&leash, None, &runner);

        // Missing target fails cleanly without modifying disk.
        let missing = exec.dispatch(&ToolCall::new(
            "edit_file",
            json::obj(vec![
                ("path", json::s("src/lib.rs")),
                ("target", json::s("does_not_exist")),
                ("replacement", json::s("x")),
            ]),
        ));
        assert!(!missing.ok);
        assert!(missing.output.contains("not found"));

        // Ambiguous target fails cleanly without modifying disk.
        let ambiguous = exec.dispatch(&ToolCall::new(
            "edit_file",
            json::obj(vec![
                ("path", json::s("src/lib.rs")),
                ("target", json::s("fn dup() {}")),
                ("replacement", json::s("fn unique() {}")),
            ]),
        ));
        assert!(!ambiguous.ok);
        assert!(ambiguous.output.contains("ambiguous"));

        // Write outside allowed_paths fails with OutsideLeash.
        let outside = exec.dispatch(&ToolCall::new(
            "edit_file",
            json::obj(vec![
                ("path", json::s("src/locked.rs")),
                ("target", json::s("fn keep() {}")),
                ("replacement", json::s("fn changed() {}")),
            ]),
        ));
        assert!(!outside.ok);
        assert!(matches!(
            outside.leash_violation,
            Some(LeashError::OutsideLeash { .. })
        ));
        assert_eq!(std::fs::read_to_string(&locked).unwrap(), "fn keep() {}\n");

        // Exact unique replacement succeeds.
        let ok = exec.dispatch(&ToolCall::new(
            "edit_file",
            json::obj(vec![
                ("path", json::s("src/lib.rs")),
                ("target", json::s("fn one() -> i32 { 1 }")),
                ("replacement", json::s("fn one() -> i32 { 42 }")),
            ]),
        ));
        assert!(ok.ok);
        assert!(ok.edit.is_some());
        assert!(std::fs::read_to_string(&file)
            .unwrap()
            .contains("fn one() -> i32 { 42 }"));
    }

    #[test]
    fn search_text_and_list_files_skip_git_and_target() {
        let wt = TempWorktree::new("search_list");
        std::fs::create_dir_all(wt.path.join("src")).unwrap();
        std::fs::create_dir_all(wt.path.join(".git")).unwrap();
        std::fs::create_dir_all(wt.path.join("target/debug")).unwrap();
        std::fs::write(wt.path.join("src/a.rs"), "pub const NEEDLE: i32 = 7;\n").unwrap();
        std::fs::write(wt.path.join(".git/config"), "NEEDLE in git\n").unwrap();
        std::fs::write(wt.path.join("target/debug/out.txt"), "NEEDLE in target\n").unwrap();

        let leash = FileLeash::new(&wt.path, &[PathBuf::from("src")]).unwrap();
        let runner = StubCheckRunner {
            passed: true,
            stdout: String::new(),
            stderr: String::new(),
        };
        let exec = ToolExecutor::new(&leash, None, &runner);

        let search = exec.dispatch(&ToolCall::new(
            "search_text",
            json::obj(vec![("query", json::s("NEEDLE"))]),
        ));
        assert!(search.ok);
        assert!(search.output.contains("src/a.rs:1:"));
        assert!(!search.output.contains(".git"));
        assert!(!search.output.contains("target"));

        let list = exec.dispatch(&ToolCall::new(
            "list_files",
            json::obj(vec![("recursive", Value::Bool(true))]),
        ));
        assert!(list.ok);
        assert!(list.output.contains("src/"));
        assert!(list.output.contains("src/a.rs"));
        assert!(!list.output.contains(".git"));
        assert!(!list.output.contains("target"));
    }

    #[test]
    fn run_check_invokes_injected_runner() {
        let wt = TempWorktree::new("check");
        let leash = FileLeash::new(&wt.path, &[]).unwrap();
        let cmd = vec!["cargo".to_string(), "test".to_string()];

        let failing = StubCheckRunner {
            passed: false,
            stdout: String::new(),
            stderr: "error[E0308]: mismatched types".to_string(),
        };
        let exec = ToolExecutor::new(&leash, Some(&cmd), &failing);
        let res = exec.dispatch(&ToolCall::new("run_check", Value::Obj(Vec::new())));
        assert!(!res.ok);
        assert!(res.output.contains("mismatched types"));
        assert_eq!(res.check_output.unwrap().exit_code, Some(1));
    }

    #[test]
    fn parses_qwen_think_fenced_xml_done_and_hand_back() {
        let fenced = "<think>let me inspect lib.rs</think>\n```json\n{\"tool\":\"read_file\",\"arguments\":{\"path\":\"src/lib.rs\"}}\n```";
        match parse_model_action(fenced, &[]) {
            ModelAction::ToolCalls(calls) => {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].name, "read_file");
                assert_eq!(calls[0].arguments.get("path").and_then(Value::as_str), Some("src/lib.rs"));
            }
            other => panic!("expected ToolCalls, got {other:?}"),
        }

        let xml = "<think>editing</think>\n<tool_call>{\"name\":\"edit_file\",\"arguments\":{\"path\":\"a.rs\",\"target\":\"1\",\"replacement\":\"2\"}}</tool_call>";
        match parse_model_action(xml, &[]) {
            ModelAction::ToolCalls(calls) => {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].name, "edit_file");
            }
            other => panic!("expected ToolCalls, got {other:?}"),
        }

        let done = "<think>all green</think>\nDONE: updated parser and verified tests";
        assert_eq!(
            parse_model_action(done, &[]),
            ModelAction::Done {
                summary: "updated parser and verified tests".to_string()
            }
        );

        let hb = "<think>cannot solve</think>\nHAND BACK: requires editing forbidden crate";
        assert_eq!(
            parse_model_action(hb, &[]),
            ModelAction::HandBack {
                reason: "requires editing forbidden crate".to_string()
            }
        );
    }
}
