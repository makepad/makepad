#![forbid(unsafe_code)]
//! Panic-free, iterative XML parser for SVG documents.
//! Enforces strict depth and node caps, strips namespace prefixes cleanly,
//! decodes XML character entities, and handles CDATA, comments, PIs, and DOCTYPE.

pub const MAX_XML_DEPTH: usize = 128;
pub const MAX_XML_NODES: usize = 65_536;

/// Flat arena node so parsing, CSS ancestor/sibling matching, and dropping
/// all use O(1) call-stack depth even on adversarially nested markup.
#[derive(Clone, Debug)]
pub struct XmlArenaNode {
    pub tag: String,
    pub attrs: Vec<(String, String)>,
    pub parent: Option<usize>,
    pub prev_sibling: Option<usize>,
    pub children: Vec<usize>,
    pub text: String,
    pub depth: usize,
    /// The source markup of a `<foreignObject>`, verbatim from its open tag through its close
    /// tag (its attributes and HTML content, text order kept); empty for every other element.
    pub raw_markup: String,
}

impl XmlArenaNode {
    /// Looks up a normalized lowercase attribute by name.
    pub fn attr(&self, name_lc: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == name_lc)
            .map(|(_, v)| v.as_str())
    }
}

/// Arena-backed parsed XML document.
#[derive(Clone, Debug, Default)]
pub struct XmlArena {
    pub nodes: Vec<XmlArenaNode>,
    pub root: Option<usize>,
    pub max_depth_seen: usize,
    pub truncated_nodes: bool,
}

impl XmlArena {
    /// Iteratively collects visible text content from a `<text>`/`<tspan>` subtree.
    pub fn collect_text(&self, root_idx: usize, out: &mut String) {
        enum Frame {
            Text(usize),
            Children(usize),
        }
        let mut stack = vec![Frame::Children(root_idx), Frame::Text(root_idx)];
        while let Some(frame) = stack.pop() {
            match frame {
                Frame::Text(idx) => {
                    if let Some(n) = self.nodes.get(idx) {
                        out.push_str(&n.text);
                    }
                }
                Frame::Children(idx) => {
                    if let Some(n) = self.nodes.get(idx) {
                        for &c in n.children.iter().rev() {
                            if let Some(cn) = self.nodes.get(c) {
                                if matches!(cn.tag.as_str(), "tspan" | "a" | "textpath") {
                                    stack.push(Frame::Children(c));
                                    stack.push(Frame::Text(c));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Tree-structured XML element (depth-capped by `parse_xml_with`).
#[derive(Clone, Debug, Default)]
pub struct XmlEl {
    pub tag: String,
    pub attrs: Vec<(String, String)>,
    pub children: Vec<XmlEl>,
    pub text: String,
}

impl Drop for XmlEl {
    fn drop(&mut self) {
        if self.children.is_empty() {
            return;
        }
        let mut stack = std::mem::take(&mut self.children);
        while let Some(mut node) = stack.pop() {
            stack.append(&mut node.children);
        }
    }
}

impl XmlEl {
    pub fn attr(&self, name_lc: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == name_lc)
            .map(|(_, v)| v.as_str())
    }

    pub fn collect_text(&self, out: &mut String) {
        let mut stack = vec![self];
        while let Some(el) = stack.pop() {
            out.push_str(&el.text);
            for c in el.children.iter().rev() {
                if matches!(c.tag.as_str(), "tspan" | "a" | "textpath") {
                    stack.push(c);
                }
            }
        }
    }
}

/// Decodes standard XML named entities and numeric decimal/hex character references.
/// Never panics on arbitrary UTF-8 input and filters out NUL (`\0`) characters.
pub fn decode_entities(s: &str) -> String {
    if !s.as_bytes().contains(&b'&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp + 1..];
        let Some(semi) = rest.as_bytes().iter().take(16).position(|&c| c == b';') else {
            out.push('&');
            continue;
        };
        let ent = &rest[..semi];
        if ent.is_empty() || ent.as_bytes().iter().any(|&c| c == b'&' || c == b'<' || c.is_ascii_whitespace()) {
            out.push('&');
            continue;
        }
        let decoded = match ent {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => {
                if let Some(hex) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X")) {
                    u32::from_str_radix(hex, 16)
                        .ok()
                        .filter(|&v| v != 0)
                        .and_then(char::from_u32)
                } else if let Some(dec) = ent.strip_prefix('#') {
                    dec.parse::<u32>()
                        .ok()
                        .filter(|&v| v != 0)
                        .and_then(char::from_u32)
                } else {
                    None
                }
            }
        };
        if let Some(ch) = decoded {
            out.push(ch);
            rest = &rest[semi + 1..];
        } else {
            out.push('&');
        }
    }
    out.push_str(rest);
    out
}

fn strip_ns_tag(name: &str) -> String {
    name.rsplit_once(':')
        .map_or(name, |(_, local)| local)
        .to_ascii_lowercase()
}

fn normalize_attr_name(raw: &str) -> (String, bool) {
    let lower = raw.to_ascii_lowercase();
    if lower == "xmlns" || lower.starts_with("xmlns:") {
        return (lower, false);
    }
    if let Some((_, local)) = lower.rsplit_once(':') {
        (local.to_owned(), true)
    } else {
        (lower, false)
    }
}

/// Iteratively parses XML markup starting at the first `<svg>` element into a flat arena.
/// Enforces `max_nodes` strictly; tracks `max_depth_seen` without recursing on the call stack.
pub fn parse_xml_arena(src: &str, max_nodes: usize) -> XmlArena {
    let src = src.strip_prefix('\u{FEFF}').unwrap_or(src);
    let b = src.as_bytes();
    let mut i = 0usize;
    let mut stack: Vec<usize> = Vec::new();
    // Where each open element's open tag starts in `src`, parallel to `stack`.
    let mut open_at: Vec<usize> = Vec::new();
    let mut arena = XmlArena::default();
    let cap = max_nodes.max(1);

    while i < b.len() {
        let Some(lt) = b[i..].iter().position(|&c| c == b'<') else {
            if let Some(&top) = stack.last() {
                arena.nodes[top].text.push_str(&decode_entities(&src[i..]));
            }
            break;
        };
        if lt > 0 {
            if let Some(&top) = stack.last() {
                arena.nodes[top].text.push_str(&decode_entities(&src[i..i + lt]));
            }
            i += lt;
        }
        let rest = &src[i..];

        // Comment: <!-- ... -->
        if rest.starts_with("<!--") {
            i = rest[4..].find("-->").map_or(b.len(), |e| i + 4 + e + 3);
            continue;
        }
        // CDATA: <![CDATA[ ... ]]>
        if rest.starts_with("<![CDATA[") {
            let (end, next_i) = match rest[9..].find("]]>") {
                Some(e) => (i + 9 + e, i + 9 + e + 3),
                None => (b.len(), b.len()),
            };
            if let Some(&top) = stack.last() {
                arena.nodes[top].text.push_str(&src[i + 9..end]);
            }
            i = next_i;
            continue;
        }
        // Processing instruction: <? ... ?>
        if rest.starts_with("<?") {
            i = rest[2..].find("?>").map_or(b.len(), |e| i + 2 + e + 2);
            continue;
        }
        // DOCTYPE / declaration: <! ... >
        if rest.starts_with("<!") {
            let mut j = i + 2;
            let mut bracket = 0usize;
            while j < b.len() {
                match b[j] {
                    b'[' => bracket += 1,
                    b']' if bracket > 0 => bracket -= 1,
                    b'>' if bracket == 0 => {
                        j += 1;
                        break;
                    }
                    _ => {}
                }
                j += 1;
            }
            i = j;
            continue;
        }
        // Close tag: </name> (panic-free even on truncated "</" at EOF)
        if rest.starts_with("</") {
            let (name_end, next_i) = match rest.find('>') {
                Some(e) => (i + e, i + e + 1),
                None => (b.len(), b.len()),
            };
            let name_start = (i + 2).min(name_end);
            let close_name = strip_ns_tag(src[name_start..name_end].trim());
            i = next_i;
            if let Some(pos) = stack.iter().rposition(|&idx| arena.nodes[idx].tag == close_name) {
                let node = &mut arena.nodes[stack[pos]];
                if node.tag == "foreignobject" {
                    node.raw_markup = src[open_at[pos].min(i)..i].to_owned();
                }
                stack.truncate(pos);
                open_at.truncate(pos);
                if stack.is_empty() && arena.root.is_some() {
                    return arena;
                }
            }
            continue;
        }

        // Open or self-closing tag
        let tag_at = i;
        let mut j = i + 1;
        while j < b.len() && !b[j].is_ascii_whitespace() && b[j] != b'>' && b[j] != b'/' && b[j] != b'<' {
            j += 1;
        }
        if j == i + 1 {
            i += 1;
            continue;
        }
        let tag = strip_ns_tag(&src[i + 1..j]);
        let mut attrs: Vec<(String, String)> = Vec::new();
        let mut unprefixed_keys: Vec<String> = Vec::new();
        let mut self_close = false;

        while j < b.len() {
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            if j >= b.len() {
                break;
            }
            if b[j] == b'>' {
                j += 1;
                break;
            }
            if b[j] == b'<' {
                break;
            }
            if b[j] == b'/' && b.get(j + 1) == Some(&b'>') {
                self_close = true;
                j += 2;
                break;
            }
            let a0 = j;
            while j < b.len()
                && !b[j].is_ascii_whitespace()
                && b[j] != b'='
                && b[j] != b'>'
                && b[j] != b'/'
                && b[j] != b'<'
            {
                j += 1;
            }
            if j == a0 {
                // Guaranteed ASCII delimiter ('=' or '/' not followed by '>')
                j += 1;
                continue;
            }
            let (aname, was_prefixed) = normalize_attr_name(&src[a0..j]);
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            let mut aval = String::new();
            if j < b.len() && b[j] == b'=' {
                j += 1;
                while j < b.len() && b[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < b.len() && (b[j] == b'"' || b[j] == b'\'') {
                    let q = b[j];
                    j += 1;
                    let v0 = j;
                    while j < b.len() && b[j] != q {
                        j += 1;
                    }
                    aval = decode_entities(&src[v0..j]);
                    if j < b.len() {
                        j += 1;
                    }
                } else {
                    let v0 = j;
                    while j < b.len() && !b[j].is_ascii_whitespace() && b[j] != b'>' && b[j] != b'<' {
                        j += 1;
                    }
                    aval = decode_entities(&src[v0..j]);
                }
            }
            // Per SVG 2, unprefixed `href` takes precedence over `xlink:href`.
            if let Some(existing) = attrs.iter_mut().find(|(k, _)| *k == aname) {
                if !was_prefixed {
                    existing.1 = aval;
                    if !unprefixed_keys.iter().any(|k| k == &aname) {
                        unprefixed_keys.push(aname);
                    }
                } else if !unprefixed_keys.iter().any(|k| k == &aname) {
                    existing.1 = aval;
                }
            } else {
                if !was_prefixed {
                    unprefixed_keys.push(aname.clone());
                }
                attrs.push((aname, aval));
            }
        }
        i = j;

        if stack.is_empty() && tag != "svg" {
            continue;
        }
        if arena.nodes.len() >= cap {
            arena.truncated_nodes = true;
            break;
        }
        let parent = stack.last().copied();
        let depth = stack.len();
        arena.max_depth_seen = arena.max_depth_seen.max(depth);
        let prev_sibling = parent.and_then(|p| arena.nodes[p].children.last().copied());
        let idx = arena.nodes.len();
        arena.nodes.push(XmlArenaNode {
            tag,
            attrs,
            parent,
            prev_sibling,
            children: Vec::new(),
            text: String::new(),
            depth,
            raw_markup: String::new(),
        });
        if let Some(p) = parent {
            arena.nodes[p].children.push(idx);
        } else {
            arena.root = Some(idx);
        }
        if self_close {
            if stack.is_empty() {
                return arena;
            }
        } else {
            stack.push(idx);
            open_at.push(tag_at);
        }
    }

    arena
}

/// Converts a subtree of `arena` into an `XmlEl` tree capped at `max_depth`.
pub fn arena_to_xml_el(arena: &XmlArena, root_idx: usize, max_depth: usize) -> Option<XmlEl> {
    let root = arena.nodes.get(root_idx)?;
    let mut root_el = XmlEl {
        tag: root.tag.clone(),
        attrs: root.attrs.clone(),
        children: Vec::new(),
        text: root.text.clone(),
    };
    // Build iteratively via post-order stack to guarantee O(1) call-stack depth.
    struct BuildFrame {
        arena_idx: usize,
        depth: usize,
        next_child: usize,
        el: XmlEl,
    }
    let mut stack = vec![BuildFrame {
        arena_idx: root_idx,
        depth: 0,
        next_child: 0,
        el: std::mem::take(&mut root_el),
    }];

    while let Some(top) = stack.last_mut() {
        let children = &arena.nodes[top.arena_idx].children;
        if top.depth < max_depth && top.next_child < children.len() {
            let child_idx = children[top.next_child];
            top.next_child += 1;
            let cn = &arena.nodes[child_idx];
            let next_depth = top.depth + 1;
            stack.push(BuildFrame {
                arena_idx: child_idx,
                depth: next_depth,
                next_child: 0,
                el: XmlEl {
                    tag: cn.tag.clone(),
                    attrs: cn.attrs.clone(),
                    children: Vec::new(),
                    text: cn.text.clone(),
                },
            });
        } else if let Some(done) = stack.pop() {
            if let Some(parent) = stack.last_mut() {
                parent.el.children.push(done.el);
            } else {
                return Some(done.el);
            }
        }
    }
    None
}

/// Parses XML into a depth- and node-bounded `XmlEl` tree using default limits.
pub fn parse_xml(src: &str) -> Option<XmlEl> {
    parse_xml_with(src, MAX_XML_DEPTH, MAX_XML_NODES)
}

/// Parses XML into an `XmlEl` tree with explicit `max_depth` and `max_nodes` caps.
pub fn parse_xml_with(src: &str, max_depth: usize, max_nodes: usize) -> Option<XmlEl> {
    let arena = parse_xml_arena(src, max_nodes);
    let root = arena.root?;
    arena_to_xml_el(&arena, root, max_depth)
}
