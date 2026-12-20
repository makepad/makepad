use crate::catalog::{date, LEVELS};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

fn files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    for entry in fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let kind = entry.file_type().map_err(|e| e.to_string())?;
        if kind.is_symlink() {
            return Err(format!("{}: symlink inside docs library", path.display()));
        }
        if kind.is_dir() {
            files(&path, out)?;
        } else if matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("md" | "toml")
        ) {
            out.push(path);
        }
    }
    Ok(())
}

pub fn hygiene(s: &str) -> bool {
    let markers = [
        concat!("G", "PL-"),
        concat!("GNU General ", "Public License"),
        concat!("local/", "agent_state/"),
        concat!("/Users", "/"),
        concat!("/home", "/"),
    ];
    if markers.iter().any(|m| s.contains(m)) {
        return false;
    }
    for token in s.split(|c: char| !c.is_ascii_digit() && c != '.') {
        let v: Vec<_> = token.trim_matches('.').split('.').collect();
        if v.len() >= 4 {
            for w in v.windows(4) {
                if let [Ok(a), Ok(b), Ok(_), Ok(_)] = [w[0], w[1], w[2], w[3]].map(str::parse::<u8>)
                {
                    if a == 10 || a == 192 && b == 168 || a == 172 && (16..=31).contains(&b) {
                        return false;
                    }
                }
            }
        }
        if token.starts_with(concat!("192.", "168.")) || token.starts_with(concat!("10.0.", "0.")) {
            return false;
        }
    }
    true
}

fn links(path: &Path, line: &str, line_number: usize) -> Result<(), String> {
    let mut rest = line;
    while let Some((_, tail)) = rest.split_once("](") {
        let mut depth = 1;
        let mut end = None;
        for (i, c) in tail.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(i);
                        break;
                    }
                }
                _ => (),
            }
        }
        let end = end.ok_or_else(|| format!("line {}: unclosed link", line_number))?;
        let dest = &tail[..end];
        rest = &tail[end + 1..];
        let dest = if let Some(s) = dest.strip_prefix('<') {
            s.split_once('>').map(|v| v.0).ok_or("invalid angle link")?
        } else {
            dest.split_ascii_whitespace().next().unwrap_or("")
        };
        let dest = dest.split('#').next().unwrap();
        if dest.is_empty()
            || dest.starts_with("https://")
            || dest.starts_with("http://")
            || dest.starts_with("mailto:")
        {
            continue;
        }
        if Path::new(dest).is_absolute() || !path.parent().unwrap().join(dest).is_file() {
            return Err(format!("line {}: broken relative link {dest}", line_number));
        }
    }
    Ok(())
}

#[derive(Default)]
pub struct Documents {
    pub levels: Vec<String>,
    pub inline_tags: [usize; LEVELS.len()],
}

fn markdown(
    path: &Path,
    data: &str,
    ids: &mut BTreeSet<String>,
    inline_tags: &mut [usize; LEVELS.len()],
) -> Result<String, String> {
    let mut lines = data.lines();
    if lines.next() != Some("---") {
        return Err("missing frontmatter".into());
    }
    let mut fm = BTreeMap::new();
    loop {
        let s = lines.next().ok_or("unclosed frontmatter")?;
        if s == "---" {
            break;
        }
        let (key, v) = s.split_once(':').ok_or("invalid frontmatter")?;
        let v = v.trim().trim_matches('"');
        if v.is_empty() || fm.insert(key.trim(), v).is_some() {
            return Err(format!("empty or repeated {key}"));
        }
    }
    for key in [
        "doc_id",
        "platform",
        "last_verified",
        "revision",
        "confidence",
        "upstream_baseline",
        "applies_to",
    ] {
        if !fm.contains_key(key) {
            return Err(format!("missing frontmatter field {key}"));
        }
    }
    if !ids.insert(fm["doc_id"].into()) {
        return Err(format!("duplicate doc_id {}", fm["doc_id"]));
    }
    if !date(fm["last_verified"])
        || fm["revision"].parse::<u64>().unwrap_or(0) == 0
        || !LEVELS.contains(&fm["confidence"])
    {
        return Err("invalid frontmatter date, revision or confidence".into());
    }
    let mut headings = Vec::new();
    let mut fence = None;
    let tags = LEVELS.map(|level| format!("[{level}]"));
    for (n, line) in data.lines().enumerate() {
        let trim = line.trim_start();
        if let Some(marker) = ["```", "~~~"].iter().find(|m| trim.starts_with(**m)) {
            if fence == Some(*marker) {
                fence = None;
            } else if fence.is_none() {
                fence = Some(*marker);
            }
            continue;
        }
        if fence.is_some() {
            continue;
        }
        if line.starts_with("## ") {
            headings.push(line);
        }
        for (total, tag) in inline_tags.iter_mut().zip(&tags) {
            *total += line.matches(tag.as_str()).count();
        }
        links(path, line, n + 1)?;
    }
    if !headings.ends_with(&["## Open Unknowns & Active RE Frontier", "## Revision Log"]) {
        return Err("missing or misplaced closing sections".into());
    }
    Ok(fm["confidence"].into())
}

pub fn documents(root: &Path) -> Result<Documents, String> {
    let mut paths = Vec::new();
    files(root, &mut paths)?;
    paths.sort();
    let mut ids = BTreeSet::new();
    let mut documents = Documents::default();
    for p in paths {
        let data = fs::read_to_string(&p).map_err(|e| e.to_string())?;
        if let Some(n) = data.lines().position(|s| !hygiene(s)) {
            return Err(format!(
                "{}:{}: privacy or license marker",
                p.display(),
                n + 1
            ));
        }
        if p.extension().is_some_and(|e| e == "toml") {
            for (i, line) in data.lines().enumerate() {
                links(&p, line, i + 1).map_err(|e| format!("{}: {e}", p.display()))?;
            }
        } else {
            let level = markdown(&p, &data, &mut ids, &mut documents.inline_tags)
                .map_err(|e| format!("{}: {e}", p.display()))?;
            documents.levels.push(level);
        }
    }
    if documents.levels.is_empty() {
        return Err("no Markdown specs".into());
    }
    Ok(documents)
}
