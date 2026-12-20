//! Whole `.rs` files, as they are, beside the semantic views of their items.
use super::format::Output;
use super::index::{source, span, CodeViewIndex};
use super::Query;
use crate::json::Json;
use crate::program::{DefId, Program};
use std::collections::BTreeMap;

pub(super) fn shown(path: &str) -> String {
    std::path::Path::new(path).strip_prefix(crate::dirs::workspace_dir())
        .map_or_else(|_| path.to_owned(), |p| p.display().to_string())
}

impl CodeViewIndex {
    /// The authored module files of the indexed crates.
    pub(super) fn sources(&self, p: &Program) -> BTreeMap<String, u32> {
        self.file_modules.keys().filter(|&&f| p.file_paths[f as usize].ends_with(".rs"))
            .map(|&f| (p.file_paths[f as usize].clone(), f)).collect()
    }

    pub(super) fn file(&self, p: &Program, root: u32, q: &Query<'_>, params: &Json) -> Result<String, String> {
        let sources = self.sources(p);
        let mut focus: Option<DefId> = None;
        let file = if q.target.ends_with(".rs") {
            let want = q.target.trim_start_matches("./");
            let tail = format!("/{want}");
            let exact = std::path::Path::new(&crate::dirs::workspace_dir()).join(want);
            let found: Vec<_> = sources.iter().filter(|(path, _)| path.as_str() == want
                || std::path::Path::new(path) == exact || path.ends_with(&tail)).collect();
            let exact_hit = found.iter().find(|(path, _)| path.as_str() == want || std::path::Path::new(path) == exact);
            match (exact_hit, found.as_slice()) {
                (Some((_, &f)), _) | (None, [(_, &f)]) => f,
                (None, []) => return Err(format!("'{want}' is not a source file of this package")),
                _ => return Err(format!("ambiguous file '{want}': {}",
                    found.iter().map(|(path, _)| shown(path)).collect::<Vec<_>>().join(", "))),
            }
        } else {
            let d = self.resolve(p, root, q.target, q.budget)?;
            focus = Some(d);
            let (file, lo, _) = span(p, d);
            let authored = p.source_location(file, lo).source.path().to_owned();
            *sources.get(&authored).ok_or("the item's source is not a file")?
        };
        let pf = &p.files[file as usize];
        let text = String::from_utf8_lossy(&pf.src[..pf.src_len as usize]);
        let lines: Vec<_> = text.lines().collect();
        let line_of = |at: usize| pf.src[..at.min(pf.src_len as usize)].iter().filter(|&&b| b == b'\n').count() + 1;
        let (focus, focus_end) = focus.and_then(|d| {
            let (f, lo, _) = span(p, d);
            let src = source(p, d);
            // A crate or file module is the whole file: nothing to single out.
            (f == file && p.def(d).parent != crate::program::NO_DEF && !src.is_empty()).then(|| {
                let start = (src.as_ptr() as usize).wrapping_sub(pf.src.as_ptr() as usize);
                let start = if start <= lo as usize { start } else { lo as usize };
                (line_of(start), line_of(start + src.len()))
            })
        }).unwrap_or((0, 0));
        let range = params.get("lines").map_or("", Json::str);
        let (mut first, mut last) = (1, lines.len());
        if !range.is_empty() {
            let parsed = range.split_once(':').and_then(|(a, b)| Some((
                if a.is_empty() { 1 } else { a.parse().ok()? },
                if b.is_empty() { lines.len() } else { b.parse().ok()? })));
            (first, last) = parsed.filter(|&(a, b): &(usize, usize)| a >= 1 && a <= b)
                .ok_or("--lines expects START:END")?;
            last = last.min(lines.len());
        }
        let flag = |name| matches!(params.get(name), Some(Json::Bool(true)));
        let path = shown(&p.file_paths[file as usize]);
        let mut out = Output::new(q);
        out.record(&[("kind", "file"), ("path", &path)],
            &[("lines", lines.len()), ("first", first), ("last", last), ("focus", focus), ("focus_end", focus_end)],
            format!("{path} lines {first}-{last} of {}", lines.len()));
        if flag("outline") {
            let module = self.file_modules[&file];
            self.invariants(module, &mut out);
            for &d in &self.items[&module].children {
                if p.def(d).file != file { continue; }
                out.outline(&self.items[&d], 0, 0);
                self.invariants(d, &mut out);
            }
        }
        let width = last.to_string().len();
        for n in first..=last {
            let Some(line) = lines.get(n - 1) else { break };
            let plain = if flag("raw") { (*line).to_owned() } else { format!("{n:>width$}| {line}") };
            // Text rows are one line each, so an empty one keeps its place.
            out.record(&[("kind", "line"), ("text", line)], &[("line", n)], plain);
        }
        Ok(out.finish())
    }
}
