//! Minimal reader for Apple's binary device tree: enough for Boot #1's identity and watchdog
//! lookups. Nodes are `[n_props u32][n_children u32]`, props then children; a property is a
//! 32-byte NUL-padded name, a `u32` size (bit 31 is a template flag) and the value padded to 4.
use makepad_os_core::dtb::DtbMemRegion as Region;

pub const MAX_DEPTH: usize = 16;

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    let w = b.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
}

#[derive(Clone, Copy)]
pub struct Node<'a> {
    b: &'a [u8],
    at: usize,
}

pub fn root(b: &[u8]) -> Node<'_> {
    Node { b, at: 0 }
}

impl<'a> Node<'a> {
    fn counts(&self) -> Option<(u32, u32)> {
        Some((u32_at(self.b, self.at)?, u32_at(self.b, self.at + 4)?))
    }

    /// Calls `f(name, value)` per property; returns the offset after the last one.
    fn props(&self, mut f: impl FnMut(&'a [u8], &'a [u8]) -> bool) -> Option<usize> {
        let (n, _) = self.counts()?;
        let mut at = self.at + 8;
        for _ in 0..n {
            let name = self.b.get(at..at + 32)?;
            let name = &name[..name.iter().position(|&c| c == 0).unwrap_or(32)];
            let len = (u32_at(self.b, at + 32)? & 0x7FFF_FFFF) as usize;
            let value = self.b.get(at + 36..(at + 36).checked_add(len)?)?;
            if !f(name, value) {
                return None;
            }
            at = (at + 36 + len).checked_next_multiple_of(4)?;
        }
        Some(at)
    }

    pub fn prop(&self, name: &str) -> Option<&'a [u8]> {
        let mut found = None;
        self.props(|n, v| {
            if n == name.as_bytes() {
                found = Some(v);
                return false;
            }
            true
        });
        found
    }

    pub fn name(&self) -> &'a [u8] {
        let v = self.prop("name").unwrap_or(b"");
        &v[..v.iter().position(|&c| c == 0).unwrap_or(v.len())]
    }

    /// Offset just past this node and all of its descendants.
    fn end(&self, depth: usize) -> Option<usize> {
        if depth > MAX_DEPTH {
            return None;
        }
        let (_, children) = self.counts()?;
        let mut at = self.props(|_, _| true)?;
        for _ in 0..children {
            at = Node { b: self.b, at }.end(depth + 1)?;
        }
        Some(at)
    }

    /// Calls `f` per child until it returns `false`.
    pub fn children(&self, depth: usize, mut f: impl FnMut(Node<'a>) -> bool) -> Option<()> {
        let (_, children) = self.counts()?;
        let mut at = self.props(|_, _| true)?;
        for _ in 0..children {
            let child = Node { b: self.b, at };
            if !f(child) {
                return Some(());
            }
            at = child.end(depth + 1)?;
        }
        Some(())
    }

    pub fn child(&self, name: &str, depth: usize) -> Option<Node<'a>> {
        let mut found = None;
        self.children(depth, |c| {
            if c.name() == name.as_bytes() {
                found = Some(c);
            }
            found.is_none()
        })?;
        found
    }
}

pub fn cell(bytes: &[u8]) -> Option<u64> {
    match bytes.len() {
        4 => Some(u32::from_le_bytes(bytes.try_into().ok()?).into()),
        8 => Some(u64::from_le_bytes(bytes.try_into().ok()?)),
        _ => None,
    }
}

pub fn enabled(n: Node) -> bool {
    n.prop("status").is_none_or(|v| matches!(v.split(|b| *b == 0).next(), Some(b"ok" | b"okay")))
}

pub fn translate_reg(root: Node, io: Node, node: Node, index: usize, allow_absent_ranges: bool) -> Option<Region> {
    let width = |n: Node, key| match n.prop(key) {
        None => Some(8),
        Some(v) => match cell(v)? { 1 => Some(4), 2 => Some(8), _ => None },
    };
    let (a, s, p) = (width(io, "#address-cells")?, width(io, "#size-cells")?, width(root, "#address-cells")?);
    let regs = node.prop("reg")?.chunks_exact(a + s);
    if !regs.remainder().is_empty() { return None; }
    let entry = regs.into_iter().nth(index)?;
    let (base, size) = (cell(&entry[..a])?, cell(&entry[a..])?);
    base.checked_add(size)?;
    // Only the legacy window accepts the historical absent-ranges identity fallback.
    let ranges = match io.prop("ranges") { None if allow_absent_ranges => &[][..], other => other? };
    if ranges.is_empty() { return Some(Region { base, size }); }
    let mut entries = ranges.chunks_exact(a + p + s);
    if !entries.remainder().is_empty() { return None; }
    entries.find_map(|r| {
        let (child, parent, len) = (cell(&r[..a])?, cell(&r[a..a+p])?, cell(&r[a+p..])?);
        child.checked_add(len)?;
        parent.checked_add(len)?;
        let offset = base.checked_sub(child)?;
        (offset.checked_add(size)? <= len).then(|| Region { base: parent + offset, size })
    })
}
