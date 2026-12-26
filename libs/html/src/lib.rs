use makepad_live_id::*;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, Hasher, RandomState};

/// Hashes a `LiveId` — already a 64-bit hash of a name — by mixing it with a
/// per-parse random seed. Hashing it through the identity let crafted tag
/// names collide and made the close-tag pass quadratic; hashing it with
/// SipHash cost a quarter of the parse time. The seed keeps the collisions
/// unpredictable, and the multiply-fold keeps the cost to a few cycles.
#[derive(Clone, Copy)]
struct SeededLiveIdHasher {
    seed: u64,
    state: u64,
}

impl SeededLiveIdHasher {
    fn new_seed() -> Self {
        SeededLiveIdHasher {
            seed: RandomState::new().hash_one(0u64),
            state: 0,
        }
    }
}

impl Hasher for SeededLiveIdHasher {
    fn finish(&self) -> u64 {
        self.state
    }
    fn write(&mut self, bytes: &[u8]) {
        // Only reached if something other than a `LiveId` is hashed.
        for &b in bytes {
            self.write_u64(u64::from(b));
        }
    }
    fn write_u64(&mut self, id: u64) {
        let mixed = (id ^ self.seed ^ self.state).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        self.state = mixed ^ (mixed >> 29);
    }
}

impl BuildHasher for SeededLiveIdHasher {
    type Hasher = SeededLiveIdHasher;
    fn build_hasher(&self) -> SeededLiveIdHasher {
        *self
    }
}

type LiveIdMap<V> = HashMap<LiveId, V, SeededLiveIdHasher>;
type LiveIdSet = HashSet<LiveId, SeededLiveIdHasher>;

#[derive(Debug)]
pub struct HtmlError {
    pub message: String,
    pub position: usize,
}

/// Marks a node in [`HtmlDoc::closes`] / [`HtmlDoc::ends`] that opens no
/// element, or (for `closes`) opens one that has no close tag of its own.
const NO_CLOSE: usize = usize::MAX;

#[derive(Default, PartialEq)]
pub struct HtmlDoc {
    pub decoded: String,
    pub nodes: Vec<HtmlNode>,
    /// For each open tag, the index of its own close tag, or [`NO_CLOSE`]
    /// when it has none: a void element, or one ended by an enclosing
    /// element's close tag or by the end of input.
    closes: Vec<usize>,
    /// For each open tag, one past the last node of the element: past its
    /// own close tag, or the index of the enclosing close tag that ended it,
    /// or `nodes.len()`; for a void element, just past its attributes.
    /// Resolved by the parser as it goes (see `Builder`), so an element's
    /// extent is a lookup rather than a scan.
    ends: Vec<usize>,
}

#[derive(Debug, PartialEq)]
pub enum HtmlNode {
    OpenTag {
        lc: LiveId,
        nc: LiveId,
    },
    CloseTag {
        lc: LiveId,
        nc: LiveId,
    },
    Attribute {
        lc: LiveId,
        nc: LiveId,
        start: usize,
        end: usize,
    },
    Text {
        start: usize,
        end: usize,
        all_ws: bool,
    },
}
/*
/// A standalone owned copy of an HTML attribute.
#[derive(Debug, Clone)]
pub struct HtmlAttribute {
    /// The LiveID of this attribute's key converted to lowercase.
    pub lc: LiveId,
    /// The LiveID of this attribute's key in its original normal case.
    pub nc: LiveId,
    /// The value of this attribute.
    pub value: String,
}*/

pub struct HtmlWalker<'a> {
    decoded: &'a str,
    closes: &'a [usize],
    ends: &'a [usize],
    pub nodes: &'a [HtmlNode],
    pub index: usize,
}

impl<'a> HtmlWalker<'a> {
    pub fn index(&self) -> usize {
        self.index
    }

    pub fn walk(&mut self) {
        if self.index < self.nodes.len() {
            for i in self.index + 1..self.nodes.len() {
                // we skip attributes
                if let HtmlNode::Attribute { .. } = &self.nodes[i] {
                } else {
                    self.index = i;
                    return;
                }
            }
            self.index = self.nodes.len();
        }
    }

    /// A walker over the same document positioned at `index`.
    pub fn at(&self, index: usize) -> HtmlWalker<'a> {
        HtmlWalker {
            decoded: self.decoded,
            closes: self.closes,
            ends: self.ends,
            nodes: self.nodes,
            index,
        }
    }

    /// Index of the close tag that ends the element whose open tag the
    /// walker is on, or `None` when the walker is not on an open tag or the
    /// element has no close tag of its own — a void element such as `<br>`,
    /// or one ended by an enclosing element's close tag or by the end of
    /// input. See [`HtmlWalker::end_index`] for where such an element ends.
    pub fn close_index(&self) -> Option<usize> {
        match self.closes.get(self.index) {
            Some(&close) if close != NO_CLOSE => Some(close),
            _ => None,
        }
    }

    /// One past the last node of the element whose open tag the walker is
    /// on: past its own close tag; or the index of the enclosing close tag
    /// that ended it, or the end of the document, when it has none; or, for
    /// a void element, just past its attributes. `None` when the walker is
    /// not on an open tag. The element's content is
    /// `nodes[index + 1..close_index().unwrap_or(end_index())]`.
    pub fn end_index(&self) -> Option<usize> {
        match self.ends.get(self.index) {
            Some(&end) if end != NO_CLOSE => Some(end),
            _ => None,
        }
    }

    /// Advances to the close tag matching the open tag the walker is on.
    ///
    /// The walker does not move when the element has no close tag of its own,
    /// so the caller's own `walk()` still visits the following nodes and any
    /// enclosing close tag is still delivered. It used to count every open tag
    /// toward a nesting depth; a void element written without a slash emits
    /// no close tag, so each one left the depth unbalanced and the jump
    /// swallowed the rest of the document.
    pub fn jump_to_close(&mut self) {
        if let Some(close) = self.close_index() {
            self.index = close;
        }
    }

    pub fn done(&self) -> bool {
        self.index >= self.nodes.len()
    }
    /*
    /// Iterates over and returns a list of all attributes for the current open HTML tag.
    pub fn collect_attributes(&self) -> Vec<HtmlAttribute> {
        let mut attrs = Vec::new();
        for node in &self.nodes[self.index ..] {
            match node {
                HtmlNode::Attribute { lc, nc, start, end } => {
                    attrs.push(HtmlAttribute {
                        lc: *lc,
                        nc: *nc,
                        value: String::from(&self.decoded[*start..*end]),
                    });
                }
                HtmlNode::CloseTag { .. } => break,
                _ => continue,
            }
        }
        attrs
    }
    */
    /// Returns the first attribute of the currently-opened Html tag
    /// whose key matches the given `flc` LiveId, which should be all lowercase.
    ///
    /// Matching is done after converting all attribute keys to lowercase.
    pub fn find_attr_lc(&self, flc: LiveId) -> Option<&'a str> {
        for i in (self.index + 1)..self.nodes.len() {
            match &self.nodes[i] {
                HtmlNode::OpenTag { .. } | HtmlNode::CloseTag { .. } => return None,
                HtmlNode::Attribute {
                    lc,
                    nc: _,
                    start,
                    end,
                } if *lc == flc => return Some(&self.decoded[*start..*end]),
                _ => (),
            }
        }
        None
    }

    pub fn while_attr_lc(&mut self) -> Option<(LiveId, &'a str)> {
        if self.index < self.nodes.len() {
            match &self.nodes[self.index] {
                HtmlNode::Attribute {
                    lc,
                    nc: _,
                    start,
                    end,
                } => {
                    self.index += 1;
                    return Some((*lc, &self.decoded[*start..*end]));
                }
                _ => (),
            }
        }
        None
    }

    /// Returns the first attribute of the currently-opened Html tag
    /// whose key matches the given `fnc` LiveId, which is case-sensitive.
    ///
    /// Matching is done in a case-sensitive manner.
    pub fn find_attr_nc(&self, fnc: LiveId) -> Option<&'a str> {
        for i in (self.index + 1)..self.nodes.len() {
            match &self.nodes[i] {
                HtmlNode::OpenTag { .. } | HtmlNode::CloseTag { .. } => return None,
                HtmlNode::Attribute {
                    lc: _,
                    nc,
                    start,
                    end,
                } if *nc == fnc => return Some(&self.decoded[*start..*end]),
                _ => (),
            }
        }
        None
    }

    /// Returns the first non-empty text at or after the current position,
    /// stopping at the first close tag.
    ///
    /// The parser emits a zero-length `Text` node in front of every tag, so
    /// those are skipped: otherwise `<a href="x"><b>label</b></a>` reports no
    /// text at all rather than `label`.
    pub fn find_text(&self) -> Option<&'a str> {
        for i in self.index..self.nodes.len() {
            match &self.nodes[i] {
                HtmlNode::CloseTag { .. } => return None,
                HtmlNode::Text { start, end, .. } if start != end => {
                    return Some(&self.decoded[*start..*end]);
                }
                _ => (),
            }
        }
        None
    }

    /// Returns the first text inside the next `tag` element at or after the
    /// current position — anywhere in that element, not only before its
    /// first child — or `None` if that element has no text. It does not
    /// move on to a later element of the same name. `tag` is matched
    /// against the lowercased tag id, since HTML tag names are
    /// case-insensitive.
    pub fn find_tag_text(&self, tag: LiveId) -> Option<&'a str> {
        let open = (self.index..self.nodes.len())
            .find(|&i| matches!(&self.nodes[i], HtmlNode::OpenTag { lc, .. } if *lc == tag))?;
        let at = self.at(open);
        let content_end = at.close_index().or(at.end_index()).unwrap_or(self.nodes.len());
        self.nodes[open + 1..content_end].iter().find_map(|node| match node {
            HtmlNode::Text { start, end, .. } if start != end => Some(&self.decoded[*start..*end]),
            _ => None,
        })
    }

    pub fn text(&self) -> Option<&'a str> {
        match self.nodes.get(self.index) {
            Some(HtmlNode::Text { start, end, .. }) => Some(&self.decoded[*start..*end]),
            _ => None,
        }
    }

    pub fn text_is_all_ws(&self) -> bool {
        match self.nodes.get(self.index) {
            Some(HtmlNode::Text { all_ws, .. }) => *all_ws,
            _ => false,
        }
    }

    pub fn open_tag_lc(&self) -> Option<LiveId> {
        match self.nodes.get(self.index) {
            Some(HtmlNode::OpenTag { lc, nc: _ }) => Some(*lc),
            _ => None,
        }
    }
    pub fn open_tag_nc(&self) -> Option<LiveId> {
        match self.nodes.get(self.index) {
            Some(HtmlNode::OpenTag { lc: _, nc }) => Some(*nc),
            _ => None,
        }
    }
    pub fn open_tag(&self) -> Option<(LiveId, LiveId)> {
        match self.nodes.get(self.index) {
            Some(HtmlNode::OpenTag { lc, nc }) => Some((*lc, *nc)),
            _ => None,
        }
    }

    pub fn close_tag_lc(&self) -> Option<LiveId> {
        match self.nodes.get(self.index) {
            Some(HtmlNode::CloseTag { lc, nc: _ }) => Some(*lc),
            _ => None,
        }
    }
    pub fn close_tag_nc(&self) -> Option<LiveId> {
        match self.nodes.get(self.index) {
            Some(HtmlNode::CloseTag { lc: _, nc }) => Some(*nc),
            _ => None,
        }
    }
    pub fn close_tag(&self) -> Option<(LiveId, LiveId)> {
        match self.nodes.get(self.index) {
            Some(HtmlNode::CloseTag { lc, nc }) => Some((*lc, *nc)),
            _ => None,
        }
    }
}

impl HtmlDoc {
    pub fn new_walker(&self) -> HtmlWalker<'_> {
        self.new_walker_with_index(0)
    }

    pub fn new_walker_with_index(&self, index: usize) -> HtmlWalker<'_> {
        HtmlWalker {
            decoded: &self.decoded,
            closes: &self.closes,
            ends: &self.ends,
            index,
            nodes: &self.nodes,
        }
    }
}

/// The five characters HTML treats as whitespace.
///
/// `char::is_whitespace` follows Unicode, which also covers U+00A0 and
/// U+3000. Using it here collapsed `&nbsp;` away and ate the full-width
/// spaces in CJK text, neither of which HTML permits.
pub fn is_html_whitespace(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{c}')
}

/// The elements HTML defines as void: they never have content or an end tag,
/// so an open tag is the whole element. Written `<br>` or `<br/>`, they
/// produce the same single node.
fn is_void_element(lc: LiveId) -> bool {
    const VOID: &[LiveId] = &[
        live_id!(area),
        live_id!(base),
        live_id!(basefont),
        live_id!(bgsound),
        live_id!(br),
        live_id!(col),
        live_id!(embed),
        live_id!(frame),
        live_id!(hr),
        live_id!(img),
        live_id!(input),
        live_id!(keygen),
        live_id!(link),
        live_id!(meta),
        live_id!(param),
        live_id!(source),
        live_id!(track),
        live_id!(wbr),
    ];
    VOID.contains(&lc)
}

/// `<pre>` and `<code>` keep their whitespace verbatim.
fn preserves_whitespace(lc: LiveId) -> bool {
    lc == live_id!(pre) || lc == live_id!(code)
}

/// Accumulates the node list while tracking which elements are open, so that
/// each element's end is resolved as the tags stream past — the recovery a
/// browser's tree builder applies, in one pass:
///
/// - a close tag ends the innermost open element of its name, and everything
///   still open inside that element ends there too, without a close tag of
///   its own;
/// - a close tag that matches nothing is ignored;
/// - a void element is whole at its open tag;
/// - whatever is still open at the end of input ends there.
///
/// Whitespace collapsing follows the same stack, so a `<pre>` ended by an
/// enclosing element's close tag stops preserving whitespace at that tag.
struct Builder {
    nodes: Vec<HtmlNode>,
    closes: Vec<usize>,
    ends: Vec<usize>,
    /// Node index of each open element, outermost first.
    open: Vec<usize>,
    /// For each name, the stack depths of its open elements, ascending. A
    /// close tag finds the innermost element of its name, and a start tag
    /// finds the outermost element it implicitly closes above the nearest
    /// scope boundary, in constant time either way; scanning the stack for
    /// them made a document of nested `<div>`s quadratic.
    depths: LiveIdMap<Vec<usize>>,
    /// How many `<pre>`/`<code>` are open.
    preserving: usize,
    /// Attribute names already seen on the tag being parsed; a repeated one
    /// is dropped, as the tokenizer specifies.
    attrs_seen: LiveIdSet,
    /// Node index of the tag being parsed, so input ending inside it can
    /// drop it whole.
    tag_start: usize,
    /// A `<pre>` (or `<listing>`/`<textarea>`) just opened: the tree builder
    /// ignores a newline that immediately follows it.
    skip_leading_lf: bool,
}

impl Builder {
    fn new(body_len: usize) -> Self {
        Builder {
            nodes: Vec::new(),
            closes: Vec::new(),
            ends: Vec::new(),
            open: Vec::new(),
            depths: LiveIdMap::with_hasher(SeededLiveIdHasher::new_seed()),
            preserving: 0,
            attrs_seen: LiveIdSet::with_hasher(SeededLiveIdHasher::new_seed()),
            tag_start: 0,
            skip_leading_lf: false,
        }
        .with_capacity_hint(body_len)
    }

    fn with_capacity_hint(self, _body_len: usize) -> Self {
        // `nodes` deliberately gets no capacity hint: its length tracks tag
        // count, not byte count, and sizing it from the body length made a
        // tag-sparse document pay a large pointless allocation.
        self
    }

    fn collapses(&self) -> bool {
        self.preserving == 0
    }

    fn push(&mut self, node: HtmlNode) -> usize {
        self.nodes.push(node);
        self.closes.push(NO_CLOSE);
        self.ends.push(NO_CLOSE);
        self.nodes.len() - 1
    }

    fn text(&mut self, start: usize, end: usize, all_ws: bool) {
        self.push(HtmlNode::Text {
            start,
            end,
            all_ws,
        });
    }

    fn name_at(&self, index: usize) -> LiveId {
        match &self.nodes[index] {
            HtmlNode::OpenTag { lc, .. } => *lc,
            _ => LiveId::empty(),
        }
    }

    /// Starts a tag; `tag_start` remembers where, for `drop_tag`.
    fn begin_tag(&mut self) {
        self.tag_start = self.nodes.len();
        // `clear` is O(buckets) unless the set is empty, and the table never
        // shrinks, so after one tag with thousands of attributes every later
        // tag with an attribute would pay that memset. Drop an oversized
        // table instead; the seed is reused, so hashing stays the same.
        if self.attrs_seen.capacity() > 64 {
            self.attrs_seen = LiveIdSet::with_hasher(*self.attrs_seen.hasher());
        } else {
            self.attrs_seen.clear();
        }
    }

    fn open_tag(&mut self, name: &str, intern: InternLiveId) {
        let lc = LiveId::from_str_lc(name);
        self.implicitly_close_for(lc);
        let index = self.push(HtmlNode::OpenTag {
            lc,
            nc: LiveId::from_str_with_intern(name, intern),
        });
        if !is_void_element(lc) {
            self.depths.entry(lc).or_default().push(self.open.len());
            self.open.push(index);
            if preserves_whitespace(lc) {
                self.preserving += 1;
            }
        }
    }

    fn attribute(&mut self, lc: LiveId, nc: LiveId, start: usize, end: usize) {
        if self.attrs_seen.insert(lc) {
            self.push(HtmlNode::Attribute { lc, nc, start, end });
        }
    }

    /// The start tag that began at `tag_start` is complete.
    fn end_open_tag(&mut self) {
        let lc = self.name_at(self.tag_start);
        if is_void_element(lc) {
            // Whole at its open tag: it ends right after its attributes.
            self.ends[self.tag_start] = self.nodes.len();
        }
        self.skip_leading_lf =
            lc == live_id!(pre) || lc == live_id!(listing) || lc == live_id!(textarea);
    }

    /// Whether the character that follows should be dropped if it is a
    /// newline; asking consumes the request.
    fn take_skip_leading_lf(&mut self) -> bool {
        std::mem::take(&mut self.skip_leading_lf)
    }

    /// `<x/>`: the start tag that began at `tag_start` closes itself. A
    /// close tag is synthesized for it — HTML would ignore the slash on a
    /// non-void element, but the SVG parser is built on this walker and XML
    /// needs it — except for a void element, which has no close tag by
    /// definition and whose `<br/>` and `<br>` must be the same node.
    fn self_close(&mut self) {
        let Some(HtmlNode::OpenTag { lc, nc }) = self.nodes.get(self.tag_start) else {
            return;
        };
        let (lc, nc) = (*lc, *nc);
        if is_void_element(lc) {
            self.ends[self.tag_start] = self.nodes.len();
        } else {
            let index = self.push(HtmlNode::CloseTag { lc, nc });
            self.close(lc, index);
        }
    }

    fn close_tag(&mut self, name: &str, intern: InternLiveId) {
        let lc = LiveId::from_str_lc(name);
        if lc == live_id!(br) {
            // The tree builder reads `</br>` as `<br>`: `x</br>y` breaks the
            // line, where a stray close tag would have closed nothing.
            self.begin_tag();
            self.open_tag(name, intern);
            self.end_open_tag();
            return;
        }
        let index = self.push(HtmlNode::CloseTag {
            lc,
            nc: LiveId::from_str_with_intern(name, intern),
        });
        self.close(lc, index);
    }

    /// The close tag at `index` ends the innermost open `lc`, and everything
    /// opened inside it.
    fn close(&mut self, lc: LiveId, index: usize) {
        // The innermost open element of this name, or nothing to close.
        let Some(pos) = self.innermost(lc) else {
            return;
        };
        self.closes[self.open[pos]] = index;
        self.ends[self.open[pos]] = index + 1;
        self.end_from(pos + 1, index);
        self.end_open_element(pos);
    }

    /// Ends every open element from stack depth `from` up, at node `at` —
    /// they never had a close tag of their own — and drops them.
    fn end_from(&mut self, from: usize, at: usize) {
        for depth in (from..self.open.len()).rev() {
            self.ends[self.open[depth]] = at;
            self.end_open_element(depth);
        }
    }

    /// Drops the element at stack depth `depth` (which must be the top) from
    /// the bookkeeping.
    fn end_open_element(&mut self, depth: usize) {
        let name = self.name_at(self.open[depth]);
        if let Some(depths) = self.depths.get_mut(&name) {
            depths.pop();
        }
        if preserves_whitespace(name) {
            self.preserving = self.preserving.saturating_sub(1);
        }
        self.open.truncate(depth);
    }

    /// Stack depth of the innermost open element named `lc`.
    fn innermost(&self, lc: LiveId) -> Option<usize> {
        self.depths.get(&lc).and_then(|d| d.last().copied())
    }

    /// Ends the outermost open element named in `targets` that lies above
    /// the nearest open element named in `scope`, and everything inside it,
    /// at the node about to be pushed. With `current_only`, only the
    /// innermost open element is considered.
    fn close_in_scope(&mut self, targets: &[LiveId], scope: &[LiveId], current_only: bool) {
        let at = self.nodes.len();
        if current_only {
            if let Some(&top) = self.open.last() {
                if targets.contains(&self.name_at(top)) {
                    self.end_from(self.open.len() - 1, at);
                }
            }
            return;
        }
        // Everything at or below the nearest scope boundary is out of reach.
        let floor = scope
            .iter()
            .filter_map(|&name| self.innermost(name))
            .max()
            .map_or(0, |boundary| boundary + 1);
        // The outermost target above it; each name's depths are ascending.
        let found = targets
            .iter()
            .filter_map(|name| {
                let depths = self.depths.get(name)?;
                let first_above = depths.partition_point(|&depth| depth < floor);
                depths.get(first_above).copied()
            })
            .min();
        if let Some(depth) = found {
            self.end_from(depth, at);
        }
    }

    /// What a start tag implicitly closes, per the tree builder's "in body"
    /// and table insertion modes: a block start tag closes an open `<p>`;
    /// a heading closes a heading that is the current node; `<li>` closes
    /// an open item up to its list; `<dd>`/`<dt>` likewise; a cell closes an
    /// open cell up to its row; a row closes an open row and its cells; a
    /// table section or a caption closes an open section, row and cells; all
    /// of these table parts close an open caption; a second `<a>`
    /// closes the first. This is what makes `<li>a<li>b` two items and
    /// `<a href=1>x<a href=2>y</a>` two links, for every consumer alike.
    fn implicitly_close_for(&mut self, lc: LiveId) {
        const CLOSES_P: &[LiveId] = &[
            live_id!(address), live_id!(article), live_id!(aside), live_id!(blockquote),
            live_id!(center), live_id!(details), live_id!(dialog), live_id!(dir),
            live_id!(div), live_id!(dl), live_id!(fieldset), live_id!(figcaption),
            live_id!(figure), live_id!(footer), live_id!(form), live_id!(header),
            live_id!(hgroup), live_id!(hr), live_id!(main), live_id!(menu), live_id!(nav),
            live_id!(ol), live_id!(p), live_id!(pre), live_id!(listing), live_id!(search),
            live_id!(section), live_id!(summary), live_id!(table), live_id!(ul),
            live_id!(xmp), live_id!(plaintext), live_id!(li), live_id!(dd), live_id!(dt),
            live_id!(h1), live_id!(h2), live_id!(h3), live_id!(h4), live_id!(h5), live_id!(h6),
        ];
        const P: &[LiveId] = &[live_id!(p)];
        // The tree builder's "button scope" and "default scope" boundaries,
        // restricted to elements this parser's consumers use.
        const BUTTON_SCOPE: &[LiveId] = &[live_id!(table), live_id!(td), live_id!(th), live_id!(button)];
        const DEFAULT_SCOPE: &[LiveId] = &[live_id!(table), live_id!(td), live_id!(th)];
        const HEADINGS: &[LiveId] = &[
            live_id!(h1), live_id!(h2), live_id!(h3), live_id!(h4), live_id!(h5), live_id!(h6),
        ];
        const ITEM: &[LiveId] = &[live_id!(li)];
        const LIST_ITEM_SCOPE: &[LiveId] = &[live_id!(ul), live_id!(ol), live_id!(table), live_id!(td), live_id!(th)];
        const DEFINITION: &[LiveId] = &[live_id!(dd), live_id!(dt)];
        const CELLS: &[LiveId] = &[live_id!(td), live_id!(th)];
        const ROW_CONTEXT: &[LiveId] = &[live_id!(tr), live_id!(table)];
        const ROW_AND_CELLS: &[LiveId] = &[live_id!(tr), live_id!(td), live_id!(th)];
        const SECTIONS: &[LiveId] = &[live_id!(thead), live_id!(tbody), live_id!(tfoot)];
        const TABLE_BODY_CONTEXT: &[LiveId] = &[live_id!(table), live_id!(thead), live_id!(tbody), live_id!(tfoot)];
        const SECTION_ROW_AND_CELLS: &[LiveId] = &[
            live_id!(thead), live_id!(tbody), live_id!(tfoot), live_id!(tr), live_id!(td), live_id!(th),
        ];
        const TABLE_CONTEXT: &[LiveId] = &[live_id!(table)];
        const CAPTION: &[LiveId] = &[live_id!(caption)];
        const ANCHOR: &[LiveId] = &[live_id!(a)];
        const BUTTON: &[LiveId] = &[live_id!(button)];

        if CLOSES_P.contains(&lc) {
            self.close_in_scope(P, BUTTON_SCOPE, false);
        }
        if lc == live_id!(caption) || SECTION_ROW_AND_CELLS.contains(&lc) {
            self.close_in_scope(CAPTION, TABLE_CONTEXT, false);
        }
        if HEADINGS.contains(&lc) {
            self.close_in_scope(HEADINGS, &[], true);
        } else if lc == live_id!(li) {
            self.close_in_scope(ITEM, LIST_ITEM_SCOPE, false);
        } else if DEFINITION.contains(&lc) {
            self.close_in_scope(DEFINITION, DEFAULT_SCOPE, false);
        } else if CELLS.contains(&lc) {
            self.close_in_scope(CELLS, ROW_CONTEXT, false);
        } else if lc == live_id!(tr) {
            self.close_in_scope(ROW_AND_CELLS, TABLE_BODY_CONTEXT, false);
        } else if lc == live_id!(caption) || SECTIONS.contains(&lc) {
            self.close_in_scope(SECTION_ROW_AND_CELLS, TABLE_CONTEXT, false);
        } else if lc == live_id!(a) {
            self.close_in_scope(ANCHOR, DEFAULT_SCOPE, false);
        } else if lc == live_id!(button) {
            self.close_in_scope(BUTTON, DEFAULT_SCOPE, false);
        }
    }

    /// Input ended inside the tag that began at `tag_start`: drop it whole,
    /// as a browser drops a tag cut off by end of input.
    fn drop_tag(&mut self) {
        if self.open.last() == Some(&self.tag_start) {
            self.end_open_element(self.open.len() - 1);
        }
        self.nodes.truncate(self.tag_start);
        self.closes.truncate(self.tag_start);
        self.ends.truncate(self.tag_start);
    }

    fn finish(mut self, decoded: String) -> HtmlDoc {
        let end = self.nodes.len();
        for &j in &self.open {
            self.ends[j] = end;
        }
        HtmlDoc {
            decoded,
            nodes: self.nodes,
            closes: self.closes,
            ends: self.ends,
        }
    }
}

/// Parses `body` into a flat node list.
///
/// The tokenizer follows the WHATWG HTML tokenizer's states and its recovery
/// rules for malformed input, so a broken document produces the same tokens a
/// browser would build from it, and each element's end is resolved as the tree
/// builder would resolve it (see [`Builder`]). Two deliberate departures:
/// `<x/>` emits a close tag for a non-void `x`, because the SVG parser is
/// built on this walker and XML needs it; and named character references
/// require their `;` — the legacy no-semicolon names are not supported.
///
/// Parsing never fails. When `errors` is `Some`, everything that was wrong
/// with the input is recorded there with its byte offset in `body`.
pub fn parse_html(
    body: &str,
    errors: &mut Option<Vec<HtmlError>>,
    intern: InternLiveId,
) -> HtmlDoc {
    /// Tokenizer states, named after their WHATWG counterparts where one
    /// exists.
    enum State {
        /// Between tags.
        Text {
            /// Where this text run starts in `decoded`.
            dec_start: usize,
            /// One past the last non-whitespace character in `decoded`.
            /// Drives whitespace collapsing, and the node's `all_ws` flag
            /// (`last_non_whitespace <= dec_start` means none in this run).
            /// It may sit before `dec_start`: a run that follows a comment
            /// continues the previous run's collapsing, since the comment
            /// was never content.
            last_non_whitespace: usize,
            collapse_ws: bool,
            /// This run follows `<pre>`: a newline as its first character
            /// is not content, as the tree builder specifies.
            skip_lf: bool,
        },
        /// `<` seen; holds the byte index after it.
        TagOpen(usize),
        /// Inside a start tag's name; holds the name's first byte index.
        TagName(usize),
        /// `</` seen; holds the byte index after it.
        EndTagOpen(usize),
        /// Inside an end tag's name; holds the name's first byte index.
        EndTagName(usize),
        /// After an end tag's name. End tags carry no attributes, so
        /// everything up to `>` is discarded — and the tag is only emitted
        /// once its `>` arrives.
        AfterEndTagName(usize, usize),
        /// `/` seen inside a start tag; `>` now self-closes it.
        SelfClosingStartTag,
        /// Between attributes.
        BeforeAttributeName,
        /// Inside an attribute name; holds its first byte index.
        AttributeName(usize),
        /// After an attribute name, before knowing whether `=` follows.
        AfterAttributeName(LiveId, LiveId),
        /// `=` seen; waiting for the value to begin.
        BeforeAttributeValue(LiveId, LiveId),
        /// Inside a value; the index is where it starts in `decoded`.
        AttributeValueDq(LiveId, LiveId, usize),
        AttributeValueSq(LiveId, LiveId, usize),
        AttributeValueUnquoted(LiveId, LiveId, usize),
        /// `<!` seen.
        MarkupDeclarationOpen,
        /// `<!-` seen.
        MarkupDeclarationDash,
        /// `<!--` seen; a `>` here closes the comment straight away.
        CommentStart,
        /// `<!---` seen.
        CommentStartDash,
        Comment,
        /// `-` seen inside a comment.
        CommentEndDash,
        /// `--` seen inside a comment.
        CommentEnd,
        /// `--!` seen inside a comment.
        CommentEndBang,
        /// Discarding everything up to `>`: a doctype, `<?...>`, `<!x...>`,
        /// `</3...>`, or junk after an end tag's name.
        BogusComment,
    }

    /// The longest name in `match_entity` is `DownLeftRightVector`. A run of
    /// characters longer than this cannot become a named entity, so scanning
    /// stops there rather than buffering unbounded text. Numeric references
    /// have no such limit: their digits are consumed until something that
    /// is not a digit ends them.
    const MAX_ENTITY_NAME: usize = "DownLeftRightVector".len();

    /// How far a numeric reference has got.
    #[derive(Copy, Clone, PartialEq)]
    enum Numeric {
        /// Not a numeric reference.
        No,
        /// `&#` seen; `x`/`X` may still follow.
        Hash,
        /// Reading digits in this radix; the count is how many so far.
        Digits(u32, usize),
    }

    /// A character reference currently being scanned.
    #[derive(Copy, Clone)]
    struct InEntity {
        /// Index in `decoded` of the opening `&`.
        start: usize,
        /// Index in `body` of the opening `&`, for error reporting.
        src_start: usize,
        /// `last_non_whitespace` as it was *before* the `&` was appended.
        /// The reference's own characters are appended to `decoded` while
        /// it is being scanned and then truncated away again on a match, so
        /// the index has to be restored rather than recomputed.
        saved_last_non_whitespace: usize,
        numeric: Numeric,
    }

    /// Replaces the scanned reference text with `ch`, applying the same
    /// whitespace collapsing a literal character would get: `a &#32; b`
    /// reads "a b".
    fn emit_decoded(
        entity: InEntity,
        ch: char,
        decoded: &mut String,
        last_non_whitespace: &mut usize,
        collapse_ws: bool,
    ) {
        decoded.truncate(entity.start);
        if is_html_whitespace(ch) {
            *last_non_whitespace = entity.saved_last_non_whitespace;
            if !collapse_ws {
                decoded.push(ch);
            } else if *last_non_whitespace == decoded.len() {
                decoded.push(' ');
            }
        } else {
            decoded.push(ch);
            *last_non_whitespace = decoded.len();
        }
    }

    /// Ends a numeric reference that has at least one digit, decoding it.
    /// The tokenizer decodes at the first non-digit whether or not a `;`
    /// follows; a missing `;` is only a parse error.
    fn finish_numeric(
        entity: InEntity,
        decoded: &mut String,
        last_non_whitespace: &mut usize,
        collapse_ws: bool,
    ) -> bool {
        if !matches!(entity.numeric, Numeric::Digits(_, n) if n > 0) {
            return false;
        }
        match match_entity(&decoded[entity.start + 1..])
            .ok()
            .and_then(char::from_u32)
        {
            Some(ch) => {
                emit_decoded(entity, ch, decoded, last_non_whitespace, collapse_ws);
                true
            }
            None => false,
        }
    }

    /// Appends `c` to `decoded`, collapsing whitespace when asked to and
    /// decoding character references as they complete.
    #[inline]
    fn process_entity(
        c: char,
        src_pos: usize,
        in_entity: &mut Option<InEntity>,
        decoded: &mut String,
        last_non_whitespace: &mut usize,
        collapse_ws: bool,
        errors: &mut Option<Vec<HtmlError>>,
    ) {
        if let Some(entity) = *in_entity {
            match entity.numeric {
                Numeric::No => {
                    if c == ';' {
                        // Whether or not the name matches, the scan is over.
                        *in_entity = None;
                        if let Some(ch) = match_entity(&decoded[entity.start + 1..])
                            .ok()
                            .and_then(char::from_u32)
                        {
                            emit_decoded(entity, ch, decoded, last_non_whitespace, collapse_ws);
                            return;
                        }
                    } else if c == '#' && decoded.len() == entity.start + 1 {
                        in_entity.as_mut().unwrap().numeric = Numeric::Hash;
                    } else if !c.is_ascii_alphanumeric()
                        || decoded.len() - entity.start > MAX_ENTITY_NAME
                    {
                        // Definitely not a reference; what was scanned stays text.
                        *in_entity = None;
                    }
                }
                Numeric::Hash => {
                    if c == 'x' || c == 'X' {
                        in_entity.as_mut().unwrap().numeric = Numeric::Digits(16, 0);
                    } else if c.is_ascii_digit() {
                        in_entity.as_mut().unwrap().numeric = Numeric::Digits(10, 1);
                    } else {
                        // `&#` followed by no digits: literal text.
                        *in_entity = None;
                    }
                }
                Numeric::Digits(radix, count) => {
                    if c.to_digit(radix).is_some() {
                        in_entity.as_mut().unwrap().numeric = Numeric::Digits(radix, count + 1);
                    } else {
                        *in_entity = None;
                        if count > 0 {
                            let decoded_ok =
                                finish_numeric(entity, decoded, last_non_whitespace, collapse_ws);
                            if c == ';' {
                                // The `;` belongs to the reference, decoded or not.
                                if !decoded_ok {
                                    decoded.push(c);
                                    *last_non_whitespace = decoded.len();
                                }
                                return;
                            }
                            if decoded_ok {
                                report(
                                    errors,
                                    "Missing semicolon after character reference",
                                    src_pos,
                                );
                            }
                        }
                    }
                }
            }
        }
        if c == '&' {
            *in_entity = Some(InEntity {
                start: decoded.len(),
                src_start: src_pos,
                saved_last_non_whitespace: *last_non_whitespace,
                numeric: Numeric::No,
            });
        }
        if collapse_ws && is_html_whitespace(c) {
            if *last_non_whitespace == decoded.len() {
                decoded.push(' ');
            }
        } else {
            decoded.push(c);
            if !is_html_whitespace(c) {
                *last_non_whitespace = decoded.len();
            }
        }
    }

    fn report(errors: &mut Option<Vec<HtmlError>>, message: &str, position: usize) {
        if let Some(errors) = errors {
            errors.push(HtmlError {
                message: message.into(),
                position,
            });
        }
    }

    /// Ends a reference still being scanned when its text run ends. A
    /// numeric reference with digits is decoded, as the tokenizer would; a
    /// named one is reported and left as text. Letting it survive across a
    /// tag or a closing quote is what used to let a later `;` truncate
    /// `decoded` back past text already committed to a node.
    fn end_entity(
        in_entity: &mut Option<InEntity>,
        decoded: &mut String,
        last_non_whitespace: &mut usize,
        collapse_ws: bool,
        errors: &mut Option<Vec<HtmlError>>,
    ) {
        if let Some(entity) = in_entity.take() {
            if finish_numeric(entity, decoded, last_non_whitespace, collapse_ws) {
                report(
                    errors,
                    "Missing semicolon after character reference",
                    entity.src_start,
                );
            } else {
                report(errors, "Unterminated entity", entity.src_start);
            }
        }
    }

    /// The text state that follows an element's tag.
    fn text_after_tag(decoded: &str, builder: &mut Builder) -> State {
        State::Text {
            dec_start: decoded.len(),
            last_non_whitespace: decoded.len(),
            collapse_ws: builder.collapses(),
            skip_lf: builder.take_skip_leading_lf(),
        }
    }

    /// The text state that follows something that produced no node — a
    /// comment, a doctype, `</>` — so it continues the run it interrupted:
    /// `a <!-- c --> b` has one space, not two.
    fn text_after_nothing(decoded: &str, builder: &Builder, last_non_whitespace: usize) -> State {
        State::Text {
            dec_start: decoded.len(),
            last_non_whitespace,
            collapse_ws: builder.collapses(),
            skip_lf: false,
        }
    }

    fn attribute_ids(name: &str, intern: InternLiveId) -> (LiveId, LiveId) {
        (
            LiveId::from_str_lc(name),
            LiveId::from_str_with_intern(name, intern),
        )
    }

    let mut b = Builder::new(body.len());
    // Decoded output never exceeds the source length, and reserving it up
    // front measurably beats growing it.
    let mut decoded = String::with_capacity(body.len());
    let mut in_entity = None;
    // Attribute values are never whitespace-collapsed, so this only exists to
    // satisfy `process_entity`; it is reset whenever a value begins.
    let mut attr_lnw = 0usize;
    // `last_non_whitespace` of the text run that the current `<` interrupted,
    // for a construct that turns out to produce no node.
    let mut lnw_before_tag = 0usize;
    // A `\r` was just read: the tokenizer's input stream turns `\r\n` and
    // lone `\r` into `\n`.
    let mut after_cr = false;
    let mut state = State::Text {
        dec_start: 0,
        last_non_whitespace: 0,
        collapse_ws: true,
        skip_lf: false,
    };

    for (i, mut c) in body.char_indices() {
        // The input stream's preprocessing: `\r\n` and `\r` become `\n`,
        // and NUL is dropped from text and replaced in attribute values, as
        // the tree builder and tokenizer respectively do. Kept to a couple of
        // compares per character: this is the hot loop.
        if after_cr {
            after_cr = false;
            if c == '\n' {
                continue;
            }
        }
        if c == '\r' {
            after_cr = true;
            c = '\n';
        } else if c == '\0' {
            if matches!(state, State::Text { .. }) {
                continue;
            }
            c = '\u{fffd}';
        }
        state = match state {
            State::Text {
                dec_start,
                mut last_non_whitespace,
                collapse_ws,
                skip_lf,
            } => {
                if skip_lf && c == '\n' {
                    // The newline right after `<pre>` is not content.
                    State::Text {
                        dec_start,
                        last_non_whitespace,
                        collapse_ws,
                        skip_lf: false,
                    }
                } else if c == '<' {
                    end_entity(
                        &mut in_entity,
                        &mut decoded,
                        &mut last_non_whitespace,
                        collapse_ws,
                        errors,
                    );
                    b.text(dec_start, decoded.len(), last_non_whitespace <= dec_start);
                    lnw_before_tag = last_non_whitespace;
                    b.begin_tag();
                    State::TagOpen(i + 1)
                } else {
                    process_entity(
                        c,
                        i,
                        &mut in_entity,
                        &mut decoded,
                        &mut last_non_whitespace,
                        collapse_ws,
                        errors,
                    );
                    State::Text {
                        dec_start,
                        last_non_whitespace,
                        collapse_ws,
                        skip_lf: false,
                    }
                }
            }
            State::TagOpen(start) => {
                if c == '!' {
                    State::MarkupDeclarationOpen
                } else if c == '/' {
                    State::EndTagOpen(i + 1)
                } else if c.is_ascii_alphabetic() {
                    State::TagName(start)
                } else if c == '?' {
                    report(errors, "Unexpected `?` after `<`", i);
                    State::BogusComment
                } else {
                    // A tag name has to start with an ASCII letter, so this
                    // `<` was never markup — `5<10`, `a < b`, `<>` — and it
                    // goes back into the text rather than starting a bogus
                    // element that would eat the rest of the line.
                    let dec_start = decoded.len();
                    decoded.push('<');
                    let mut last_non_whitespace = decoded.len();
                    let collapse_ws = b.collapses();
                    if c == '<' {
                        // `<<b>`: the second `<` may still open a tag.
                        b.text(dec_start, decoded.len(), false);
                        lnw_before_tag = last_non_whitespace;
                        b.begin_tag();
                        State::TagOpen(i + 1)
                    } else {
                        process_entity(
                            c,
                            i,
                            &mut in_entity,
                            &mut decoded,
                            &mut last_non_whitespace,
                            collapse_ws,
                            errors,
                        );
                        State::Text {
                            dec_start,
                            last_non_whitespace,
                            collapse_ws,
                            skip_lf: false,
                        }
                    }
                }
            }
            State::TagName(start) => {
                if is_html_whitespace(c) {
                    b.open_tag(&body[start..i], intern);
                    State::BeforeAttributeName
                } else if c == '/' {
                    b.open_tag(&body[start..i], intern);
                    State::SelfClosingStartTag
                } else if c == '>' {
                    b.open_tag(&body[start..i], intern);
                    b.end_open_tag();
                    text_after_tag(&decoded, &mut b)
                } else {
                    State::TagName(start)
                }
            }
            State::EndTagOpen(start) => {
                if c.is_ascii_alphabetic() {
                    State::EndTagName(start)
                } else if c == '>' {
                    // `</>` has no name to close. Ignored, as a browser does.
                    report(errors, "Missing end tag name", i);
                    text_after_nothing(&decoded, &b, lnw_before_tag)
                } else {
                    // `</3`: a bogus comment running to the next `>`.
                    report(errors, "Invalid first character of end tag name", i);
                    State::BogusComment
                }
            }
            State::EndTagName(start) => {
                if c == '>' {
                    b.close_tag(&body[start..i], intern);
                    text_after_tag(&decoded, &mut b)
                } else if is_html_whitespace(c) || c == '/' {
                    State::AfterEndTagName(start, i)
                } else {
                    State::EndTagName(start)
                }
            }
            State::AfterEndTagName(start, end) => {
                if c == '>' {
                    b.close_tag(&body[start..end], intern);
                    text_after_tag(&decoded, &mut b)
                } else if is_html_whitespace(c) || c == '/' {
                    State::AfterEndTagName(start, end)
                } else {
                    // Attributes on an end tag are discarded — along with
                    // the tag itself if `>` never comes.
                    report(errors, "Attributes on an end tag are ignored", i);
                    State::AfterEndTagName(start, end)
                }
            }
            State::SelfClosingStartTag => {
                if c == '>' {
                    b.self_close();
                    text_after_tag(&decoded, &mut b)
                } else {
                    // `<a/b>`: the slash was not a self-closing marker after
                    // all. Read on as `<a b>`.
                    report(errors, "Unexpected `/` in tag", i);
                    if is_html_whitespace(c) {
                        State::BeforeAttributeName
                    } else if c == '/' {
                        State::SelfClosingStartTag
                    } else {
                        State::AttributeName(i)
                    }
                }
            }
            State::BeforeAttributeName => {
                if is_html_whitespace(c) {
                    State::BeforeAttributeName
                } else if c == '/' {
                    State::SelfClosingStartTag
                } else if c == '>' {
                    b.end_open_tag();
                    text_after_tag(&decoded, &mut b)
                } else {
                    State::AttributeName(i)
                }
            }
            State::AttributeName(start) => {
                if is_html_whitespace(c) {
                    let (lc, nc) = attribute_ids(&body[start..i], intern);
                    State::AfterAttributeName(lc, nc)
                } else if c == '=' {
                    let (lc, nc) = attribute_ids(&body[start..i], intern);
                    State::BeforeAttributeValue(lc, nc)
                } else if c == '/' {
                    let (lc, nc) = attribute_ids(&body[start..i], intern);
                    b.attribute(lc, nc, 0, 0);
                    State::SelfClosingStartTag
                } else if c == '>' {
                    let (lc, nc) = attribute_ids(&body[start..i], intern);
                    b.attribute(lc, nc, 0, 0);
                    b.end_open_tag();
                    text_after_tag(&decoded, &mut b)
                } else {
                    State::AttributeName(start)
                }
            }
            State::AfterAttributeName(lc, nc) => {
                if is_html_whitespace(c) {
                    State::AfterAttributeName(lc, nc)
                } else if c == '=' {
                    State::BeforeAttributeValue(lc, nc)
                } else if c == '/' {
                    b.attribute(lc, nc, 0, 0);
                    State::SelfClosingStartTag
                } else if c == '>' {
                    b.attribute(lc, nc, 0, 0);
                    b.end_open_tag();
                    text_after_tag(&decoded, &mut b)
                } else {
                    b.attribute(lc, nc, 0, 0);
                    State::AttributeName(i)
                }
            }
            State::BeforeAttributeValue(lc, nc) => {
                if is_html_whitespace(c) {
                    State::BeforeAttributeValue(lc, nc)
                } else if c == '"' {
                    State::AttributeValueDq(lc, nc, decoded.len())
                } else if c == '\'' {
                    State::AttributeValueSq(lc, nc, decoded.len())
                } else if c == '>' {
                    // `<a href=>`: an empty value, and the tag ends here.
                    report(errors, "Missing attribute value", i);
                    b.attribute(lc, nc, 0, 0);
                    b.end_open_tag();
                    text_after_tag(&decoded, &mut b)
                } else {
                    let start = decoded.len();
                    attr_lnw = start;
                    process_entity(c, i, &mut in_entity, &mut decoded, &mut attr_lnw, false, errors);
                    State::AttributeValueUnquoted(lc, nc, start)
                }
            }
            State::AttributeValueDq(lc, nc, start) => {
                if c == '"' {
                    end_entity(&mut in_entity, &mut decoded, &mut attr_lnw, false, errors);
                    b.attribute(lc, nc, start, decoded.len());
                    State::BeforeAttributeName
                } else {
                    process_entity(c, i, &mut in_entity, &mut decoded, &mut attr_lnw, false, errors);
                    State::AttributeValueDq(lc, nc, start)
                }
            }
            State::AttributeValueSq(lc, nc, start) => {
                if c == '\'' {
                    end_entity(&mut in_entity, &mut decoded, &mut attr_lnw, false, errors);
                    b.attribute(lc, nc, start, decoded.len());
                    State::BeforeAttributeName
                } else {
                    process_entity(c, i, &mut in_entity, &mut decoded, &mut attr_lnw, false, errors);
                    State::AttributeValueSq(lc, nc, start)
                }
            }
            State::AttributeValueUnquoted(lc, nc, start) => {
                if is_html_whitespace(c) {
                    end_entity(&mut in_entity, &mut decoded, &mut attr_lnw, false, errors);
                    b.attribute(lc, nc, start, decoded.len());
                    State::BeforeAttributeName
                } else if c == '>' {
                    end_entity(&mut in_entity, &mut decoded, &mut attr_lnw, false, errors);
                    b.attribute(lc, nc, start, decoded.len());
                    b.end_open_tag();
                    text_after_tag(&decoded, &mut b)
                } else {
                    // Everything else, `/` included, is part of the value:
                    // `<a href=http://host/path>`.
                    process_entity(c, i, &mut in_entity, &mut decoded, &mut attr_lnw, false, errors);
                    State::AttributeValueUnquoted(lc, nc, start)
                }
            }
            State::MarkupDeclarationOpen => {
                if c == '-' {
                    State::MarkupDeclarationDash
                } else if c == '>' {
                    // `<!>`: an empty bogus comment.
                    report(errors, "Incorrectly opened comment", i);
                    text_after_nothing(&decoded, &b, lnw_before_tag)
                } else {
                    // `<!DOCTYPE ...>`, `<![CDATA[...]]>`, `<!x`: none of them
                    // produce a node, and all of them end at the next `>`.
                    State::BogusComment
                }
            }
            State::MarkupDeclarationDash => {
                if c == '-' {
                    State::CommentStart
                } else if c == '>' {
                    // `<!->` likewise.
                    report(errors, "Incorrectly opened comment", i);
                    text_after_nothing(&decoded, &b, lnw_before_tag)
                } else {
                    report(errors, "Incorrectly opened comment", i);
                    State::BogusComment
                }
            }
            State::CommentStart => {
                if c == '-' {
                    State::CommentStartDash
                } else if c == '>' {
                    // `<!-->` is a complete, empty comment.
                    report(errors, "Abruptly closed empty comment", i);
                    text_after_nothing(&decoded, &b, lnw_before_tag)
                } else {
                    State::Comment
                }
            }
            State::CommentStartDash => {
                if c == '-' {
                    State::CommentEnd
                } else if c == '>' {
                    // `<!--->` likewise.
                    report(errors, "Abruptly closed empty comment", i);
                    text_after_nothing(&decoded, &b, lnw_before_tag)
                } else {
                    State::Comment
                }
            }
            State::Comment => {
                if c == '-' {
                    State::CommentEndDash
                } else {
                    State::Comment
                }
            }
            State::CommentEndDash => {
                if c == '-' {
                    State::CommentEnd
                } else {
                    State::Comment
                }
            }
            State::CommentEnd => {
                if c == '>' {
                    text_after_nothing(&decoded, &b, lnw_before_tag)
                } else if c == '!' {
                    State::CommentEndBang
                } else if c == '-' {
                    // A longer run of dashes still lets `>` close the comment.
                    State::CommentEnd
                } else {
                    State::Comment
                }
            }
            State::CommentEndBang => {
                if c == '-' {
                    State::CommentEndDash
                } else if c == '>' {
                    // `--!>` closes a comment, with a complaint.
                    report(errors, "Incorrectly closed comment", i);
                    text_after_nothing(&decoded, &b, lnw_before_tag)
                } else {
                    State::Comment
                }
            }
            State::BogusComment => {
                if c == '>' {
                    text_after_nothing(&decoded, &b, lnw_before_tag)
                } else {
                    State::BogusComment
                }
            }
        }
    }

    match state {
        State::Text {
            dec_start,
            mut last_non_whitespace,
            collapse_ws,
            ..
        } => {
            end_entity(
                &mut in_entity,
                &mut decoded,
                &mut last_non_whitespace,
                collapse_ws,
                errors,
            );
            b.text(dec_start, decoded.len(), last_non_whitespace <= dec_start);
        }
        // `a<` and `a</`: the `<` never became a tag, so it is text.
        State::TagOpen(_) | State::EndTagOpen(_) => {
            let start = decoded.len();
            decoded.push('<');
            if matches!(state, State::EndTagOpen(_)) {
                decoded.push('/');
            }
            b.text(start, decoded.len(), false);
        }
        State::TagName(_)
        | State::EndTagName(_)
        | State::AfterEndTagName(..)
        | State::SelfClosingStartTag
        | State::BeforeAttributeName
        | State::AttributeName(_)
        | State::AfterAttributeName(..)
        | State::BeforeAttributeValue(..)
        | State::AttributeValueDq(..)
        | State::AttributeValueSq(..)
        | State::AttributeValueUnquoted(..) => {
            report(errors, "Unexpected end of input inside a tag", body.len());
            b.drop_tag();
        }
        State::MarkupDeclarationOpen
        | State::MarkupDeclarationDash
        | State::CommentStart
        | State::CommentStartDash
        | State::Comment
        | State::CommentEndDash
        | State::CommentEnd
        | State::CommentEndBang
        | State::BogusComment => {
            report(errors, "Unexpected end of input inside a comment", body.len());
        }
    }

    b.finish(decoded)
}

pub fn match_entity(what: &str) -> Result<u32, String> {
    // A numeric reference shares no prefix with any name, so check for it
    // before the table.
    if what.starts_with('#') {
        return match_numeric_entity(what);
    }
    match_named_entity(what).ok_or_else(|| "unknown html entity".into())
}

/// Binary search of [`NAMED_ENTITIES`]. `lo..hi` always spans whole entries:
/// `lo` is where one starts, `hi` is past the end of one (or its separator).
fn match_named_entity(what: &str) -> Option<u32> {
    let table = NAMED_ENTITIES.as_bytes();
    let (mut lo, mut hi) = (0, table.len());
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let start = table[lo..mid].iter().rposition(|&b| b == b' ').map_or(lo, |p| lo + p + 1);
        let end = table[mid..hi].iter().position(|&b| b == b' ').map_or(hi, |p| mid + p);
        let (name, value) = NAMED_ENTITIES[start..end].split_once('=')?;
        match name.cmp(what) {
            std::cmp::Ordering::Less => lo = end + 1,
            std::cmp::Ordering::Greater => hi = start,
            std::cmp::Ordering::Equal => return value.parse().ok(),
        }
    }
    None
}

/// Every named character reference `match_entity` knows, as `name=code point`
/// entries separated by single spaces and sorted by name in byte order.
/// One string, rather than a table of `&str`s, holds all the names in one
/// allocation with no pointer per entry.
static NAMED_ENTITIES: &str = "\
    AACUTE=193 \
    ABREVE=258 \
    AC=8766 \
    ACD=8767 \
    ACIRC=194 \
    ACUTE=180 \
    AELIG=198 \
    AElig=198 \
    AGRAVE=192 \
    ALEFSYM=8501 \
    ALPHA=913 \
    AMACR=256 \
    AMP=38 \
    AND=8743 \
    ANG=8736 \
    ANGMSD=8737 \
    ANGRT=8735 \
    ANGRTVB=8894 \
    ANGSPH=8738 \
    AOGON=260 \
    APID=8779 \
    APOS=39 \
    APPROXEQ=8778 \
    ARING=197 \
    AST=42 \
    ASYMP=8776 \
    ASYMPEQ=8781 \
    ATILDE=195 \
    AUML=196 \
    AWCONINT=8755 \
    Aacute=193 \
    Abreve=258 \
    Acirc=194 \
    Agrave=192 \
    Alpha=913 \
    Amacr=256 \
    Aogon=260 \
    Aring=197 \
    Atilde=195 \
    Auml=196 \
    BARVEE=8893 \
    BCONG=8780 \
    BDQUO=8222 \
    BECAUSE=8757 \
    BERNOU=8492 \
    BETA=914 \
    BETH=8502 \
    BETWEEN=8812 \
    BOWTIE=8904 \
    BPRIME=8245 \
    BRVBAR=166 \
    BSEMI=8271 \
    BSIM=8765 \
    BSIME=8909 \
    BSOL=92 \
    BULL=8226 \
    BUMP=8782 \
    BUMPE=8783 \
    Beta=914 \
    CACUTE=262 \
    CAP=8745 \
    CARET=8257 \
    CCARON=268 \
    CCEDIL=199 \
    CCIRC=264 \
    CCONINT=8752 \
    CDOT=266 \
    CEDIL=184 \
    CENT=162 \
    CFR=8493 \
    CHECK=10003 \
    CHI=935 \
    CIRC=710 \
    CIRE=8791 \
    CLUBS=9827 \
    COLON=58 \
    COLONE=8788 \
    COMMA=44 \
    COMMAT=64 \
    COMP=8705 \
    COMPFN=8728 \
    CONG=8773 \
    CONINT=8750 \
    COPF=8450 \
    COPROD=8720 \
    COPY=169 \
    COPYSR=8471 \
    CROSS=10007 \
    CTDOT=8943 \
    CUDARRL=10552 \
    CUDARRR=10549 \
    CUEPR=8926 \
    CUESC=8927 \
    CULARRP=10557 \
    CUP=8746 \
    CUPDOT=8845 \
    CURARRM=10556 \
    CURREN=164 \
    CUVEE=8910 \
    CUWED=8911 \
    CWCONINT=8754 \
    CWINT=8753 \
    Cacute=262 \
    Cap=8914 \
    Ccaron=268 \
    Ccedil=199 \
    Ccirc=264 \
    Cconint=8752 \
    Cdot=266 \
    Cfr=8493 \
    Chi=935 \
    Colon=8759 \
    Conint=8751 \
    Copf=8450 \
    Cup=8915 \
    DAGGER=8224 \
    DALETH=8504 \
    DARR=8659 \
    DASHV=8867 \
    DCARON=270 \
    DD=8517 \
    DDARR=8650 \
    DDOTRAHD=10513 \
    DDotrahd=10513 \
    DEG=176 \
    DELTA=916 \
    DFISHT=10623 \
    DHAR=10597 \
    DHARL=8643 \
    DHARR=8642 \
    DIAMOND=8900 \
    DIAMS=9830 \
    DISIN=8946 \
    DIVIDE=247 \
    DIVONX=8903 \
    DOLLAR=36 \
    DOWNARROWBAR=10515 \
    DOWNBREVE=785 \
    DOWNLEFTRIGHTVECTOR=10576 \
    DOWNLEFTTEEVECTOR=10590 \
    DOWNLEFTVECTORBAR=10582 \
    DOWNRIGHTTEEVECTOR=10591 \
    DOWNRIGHTVECTORBAR=10583 \
    DSTROK=272 \
    DTDOT=8945 \
    DUARR=8693 \
    DUHAR=10607 \
    DZIGRARR=10239 \
    Dagger=8225 \
    Dcaron=270 \
    Delta=916 \
    DownArrowBar=10515 \
    DownBreve=785 \
    DownLeftRightVector=10576 \
    DownLeftTeeVector=10590 \
    DownLeftVectorBar=10582 \
    DownRightTeeVector=10591 \
    DownRightVectorBar=10583 \
    Dstrok=272 \
    EACUTE=201 \
    ECARON=282 \
    ECIR=8790 \
    ECIRC=202 \
    ECOLON=8789 \
    EDOT=8785 \
    EE=8519 \
    EFDOT=8786 \
    EGRAVE=200 \
    ELL=8467 \
    EMACR=274 \
    EMPTY=8709 \
    EMSP=8195 \
    ENG=330 \
    ENSP=8194 \
    EOGON=280 \
    EPAR=8917 \
    EPSILON=917 \
    EQUALS=61 \
    EQUEST=8799 \
    EQUIV=8801 \
    ERARR=10609 \
    ERDOT=8787 \
    ESCR=8495 \
    ESDOT=8784 \
    ESIM=8770 \
    ETA=919 \
    ETH=208 \
    EUML=203 \
    EXCL=33 \
    EXIST=8707 \
    Eacute=201 \
    Ecaron=282 \
    Ecirc=202 \
    Edot=278 \
    Egrave=200 \
    Emacr=274 \
    Eogon=280 \
    Epsilon=917 \
    Escr=8496 \
    Eta=919 \
    Euml=203 \
    FEMALE=9792 \
    FLAT=9837 \
    FNOF=402 \
    FORALL=8704 \
    FORK=8916 \
    FRAC12=189 \
    FRAC13=8531 \
    FRAC14=188 \
    FRAC15=8533 \
    FRAC16=8537 \
    FRAC18=8539 \
    FRAC23=8532 \
    FRAC25=8534 \
    FRAC34=190 \
    FRAC35=8535 \
    FRAC38=8540 \
    FRAC45=8536 \
    FRAC56=8538 \
    FRAC58=8541 \
    FRAC78=8542 \
    FRASL=8260 \
    FSCR=8497 \
    Fscr=8497 \
    GAMMA=915 \
    GBREVE=286 \
    GCEDIL=290 \
    GCIRC=284 \
    GDOT=288 \
    GE=8805 \
    GEL=8923 \
    GG=8921 \
    GIMEL=8503 \
    GL=8823 \
    GNE=8809 \
    GNSIM=8935 \
    GRAVE=96 \
    GSCR=8458 \
    GSIM=8819 \
    GT=62 \
    GTDOT=8919 \
    GTRARR=10616 \
    Gamma=915 \
    Gbreve=286 \
    Gcedil=290 \
    Gcirc=284 \
    Gdot=288 \
    Gg=8921 \
    Gt=8811 \
    HAMILT=8459 \
    HARR=8660 \
    HARRCIR=10568 \
    HAT=94 \
    HCIRC=292 \
    HEARTS=9829 \
    HELLIP=8230 \
    HERCON=8889 \
    HFR=8460 \
    HOARR=8703 \
    HOMTHT=8763 \
    HOPF=8461 \
    HORBAR=8213 \
    HSTROK=294 \
    HYBULL=8259 \
    HYPHEN=8208 \
    Hat=94 \
    Hcirc=292 \
    Hfr=8460 \
    Hopf=8461 \
    Hstrok=294 \
    IACUTE=237 \
    ICIRC=238 \
    IDOT=304 \
    IEXCL=161 \
    IGRAVE=236 \
    II=8520 \
    IIINT=8749 \
    IIOTA=8489 \
    IJLIG=306 \
    IJlig=306 \
    IMACR=298 \
    IMAGE=8465 \
    IMATH=305 \
    IMOF=8887 \
    INCARE=8453 \
    INFIN=8734 \
    INT=8747 \
    INTCAL=8890 \
    IOGON=302 \
    IOTA=921 \
    IQUEST=191 \
    ISCR=8464 \
    ISIN=8712 \
    ISINDOT=8949 \
    ISINE=8953 \
    ISINS=8948 \
    ISINSV=8947 \
    ITILDE=296 \
    IUML=239 \
    Iacute=205 \
    Icirc=206 \
    Idot=304 \
    Igrave=204 \
    Imacr=298 \
    Int=8748 \
    Iogon=302 \
    Iota=921 \
    Iscr=8464 \
    Itilde=296 \
    Iuml=207 \
    JCIRC=308 \
    Jcirc=308 \
    KAPPA=922 \
    KCEDIL=310 \
    KGREEN=312 \
    Kappa=922 \
    Kcedil=310 \
    LAARR=8666 \
    LACUTE=313 \
    LAMBDA=923 \
    LANG=10216 \
    LAQUO=171 \
    LARR=8656 \
    LARRB=8676 \
    LARRBFS=10527 \
    LARRFS=10525 \
    LARRPL=10553 \
    LARRSIM=10611 \
    LATAIL=10521 \
    LBARR=10508 \
    LBBRK=10098 \
    LBRACE=123 \
    LBRACK=91 \
    LCARON=317 \
    LCEDIL=315 \
    LCEIL=8968 \
    LDCA=10550 \
    LDQUO=8220 \
    LDRDHAR=10599 \
    LDRUSHAR=10571 \
    LE=8804 \
    LEFTDOWNTEEVECTOR=10593 \
    LEFTDOWNVECTORBAR=10585 \
    LEFTTEEVECTOR=10586 \
    LEFTUPDOWNVECTOR=10577 \
    LEFTUPTEEVECTOR=10592 \
    LEFTUPVECTORBAR=10584 \
    LEFTVECTORBAR=10578 \
    LEG=8922 \
    LFISHT=10620 \
    LFLOOR=8970 \
    LG=8822 \
    LHAR=10594 \
    LHARD=8637 \
    LHARU=8636 \
    LHARUL=10602 \
    LL=8920 \
    LLARR=8647 \
    LLHARD=10603 \
    LMIDOT=319 \
    LNE=8808 \
    LNSIM=8934 \
    LOARR=8701 \
    LOWAST=8727 \
    LOWBAR=95 \
    LOZ=9674 \
    LPAR=40 \
    LRARR=8646 \
    LRHAR=8651 \
    LRHARD=10605 \
    LRM=8206 \
    LRTRI=8895 \
    LSAQUO=8249 \
    LSCR=8466 \
    LSIM=8818 \
    LSQUO=8216 \
    LSTROK=321 \
    LT=60 \
    LTDOT=8918 \
    LTHREE=8907 \
    LTIMES=8905 \
    LTLARR=10614 \
    LTRIE=8884 \
    LURDSHAR=10570 \
    LURUHAR=10598 \
    Lacute=313 \
    Lambda=923 \
    Lcaron=317 \
    Lcedil=315 \
    LeftDownTeeVector=10593 \
    LeftDownVectorBar=10585 \
    LeftTeeVector=10586 \
    LeftUpDownVector=10577 \
    LeftUpTeeVector=10592 \
    LeftUpVectorBar=10584 \
    LeftVectorBar=10578 \
    Ll=8920 \
    Lmidot=319 \
    Lscr=8466 \
    Lstrok=321 \
    Lt=8810 \
    MACR=175 \
    MALE=9794 \
    MALT=10016 \
    MAP=10501 \
    MDASH=8212 \
    MDDOT=8762 \
    MHO=8487 \
    MICRO=181 \
    MID=8739 \
    MIDDOT=183 \
    MINUS=8722 \
    MINUSB=8863 \
    MINUSD=8760 \
    MNPLUS=8723 \
    MODELS=8871 \
    MSCR=8499 \
    MU=924 \
    MUMAP=8888 \
    Map=10501 \
    Mscr=8499 \
    Mu=924 \
    NABLA=8711 \
    NACUTE=323 \
    NAP=8777 \
    NAPOS=329 \
    NATURAL=9838 \
    NBSP=160 \
    NCARON=327 \
    NCEDIL=325 \
    NCONG=8775 \
    NDASH=8211 \
    NE=8800 \
    NEARHK=10532 \
    NEARR=8663 \
    NEQUIV=8802 \
    NESEAR=10536 \
    NEXIST=8708 \
    NGE=8817 \
    NGSIM=8821 \
    NGT=8815 \
    NHARR=8654 \
    NI=8715 \
    NIS=8956 \
    NISD=8954 \
    NLARR=8653 \
    NLDR=8229 \
    NLE=8816 \
    NLSIM=8820 \
    NLT=8814 \
    NLTRI=8938 \
    NLTRIE=8940 \
    NMID=8740 \
    NOPF=8469 \
    NOT=172 \
    NOTCUPCAP=8813 \
    NOTIN=8713 \
    NOTINVB=8951 \
    NOTINVC=8950 \
    NOTNI=8716 \
    NOTNIVB=8958 \
    NOTNIVC=8957 \
    NPAR=8742 \
    NPR=8832 \
    NPRCUE=8928 \
    NRARR=8655 \
    NRTRI=8939 \
    NRTRIE=8941 \
    NSC=8833 \
    NSCCUE=8929 \
    NSIM=8769 \
    NSIME=8772 \
    NSQSUBE=8930 \
    NSQSUPE=8931 \
    NSUB=8836 \
    NSUBE=8840 \
    NSUP=8837 \
    NSUPE=8841 \
    NTGL=8825 \
    NTILDE=209 \
    NTLG=8824 \
    NU=925 \
    NUM=35 \
    NUMERO=8470 \
    NVDASH=8876 \
    NVHARR=10500 \
    NVLARR=10498 \
    NVRARR=10499 \
    NWARHK=10531 \
    NWARR=8662 \
    NWNEAR=10535 \
    Nacute=323 \
    Ncaron=327 \
    Ncedil=325 \
    Nopf=8469 \
    NotCupCap=8813 \
    Ntilde=209 \
    Nu=925 \
    OACUTE=211 \
    OAST=8859 \
    OCIR=8858 \
    OCIRC=212 \
    ODASH=8861 \
    ODBLAC=336 \
    ODOT=8857 \
    OELIG=338 \
    OElig=338 \
    OGRAVE=210 \
    OLARR=8634 \
    OLINE=8254 \
    OMACR=332 \
    OMEGA=937 \
    OMICRON=927 \
    OMINUS=8854 \
    OPLUS=8853 \
    OR=8744 \
    ORARR=8635 \
    ORDF=170 \
    ORDM=186 \
    ORIGOF=8886 \
    OSCR=8500 \
    OSLASH=216 \
    OSOL=8856 \
    OTILDE=213 \
    OTIMES=8855 \
    OUML=214 \
    Oacute=211 \
    Ocirc=212 \
    Odblac=336 \
    Ograve=210 \
    Omacr=332 \
    Omega=937 \
    Omicron=927 \
    Oslash=216 \
    Otilde=213 \
    Ouml=214 \
    PARA=182 \
    PARALLEL=8741 \
    PART=8706 \
    PERCNT=37 \
    PERIOD=46 \
    PERMIL=8240 \
    PERP=8869 \
    PERTENK=8241 \
    PHI=934 \
    PHONE=9742 \
    PI=928 \
    PIV=982 \
    PLANCK=8463 \
    PLANCKH=8462 \
    PLUS=43 \
    PLUSB=8862 \
    PLUSDO=8724 \
    PLUSMN=177 \
    POPF=8473 \
    POUND=163 \
    PR=8826 \
    PRCUE=8828 \
    PRIME=8242 \
    PRNSIM=8936 \
    PROD=8719 \
    PROP=8733 \
    PRSIM=8830 \
    PRUREL=8880 \
    PSI=936 \
    Phi=934 \
    Pi=928 \
    Popf=8473 \
    Prime=8243 \
    Psi=936 \
    QOPF=8474 \
    QPRIME=8279 \
    QUEST=63 \
    QUOT=34 \
    Qopf=8474 \
    RAARR=8667 \
    RACUTE=340 \
    RADIC=8730 \
    RANG=10217 \
    RAQUO=187 \
    RARR=8658 \
    RARRAP=10613 \
    RARRB=8677 \
    RARRBFS=10528 \
    RARRFS=10526 \
    RARRPL=10565 \
    RARRSIM=10612 \
    RARRTL=10518 \
    RATAIL=10522 \
    RATIO=8758 \
    RBARR=10509 \
    RBBRK=10099 \
    RBRACE=125 \
    RBRACK=93 \
    RBarr=10512 \
    RCARON=344 \
    RCEDIL=342 \
    RCEIL=8969 \
    RDCA=10551 \
    RDLDHAR=10601 \
    RDQUO=8221 \
    REAL=8476 \
    REG=174 \
    RFISHT=10621 \
    RFLOOR=8971 \
    RHAR=10596 \
    RHARD=8641 \
    RHARU=8640 \
    RHARUL=10604 \
    RHO=929 \
    RIGHTDOWNTEEVECTOR=10589 \
    RIGHTDOWNVECTORBAR=10581 \
    RIGHTTEEVECTOR=10587 \
    RIGHTUPDOWNVECTOR=10575 \
    RIGHTUPTEEVECTOR=10588 \
    RIGHTUPVECTORBAR=10580 \
    RIGHTVECTORBAR=10579 \
    RLARR=8644 \
    RLHAR=8652 \
    RLM=8207 \
    ROARR=8702 \
    ROPF=8477 \
    ROUNDIMPLIES=10608 \
    RPAR=41 \
    RRARR=8649 \
    RSAQUO=8250 \
    RSCR=8475 \
    RSQUO=8217 \
    RTHREE=8908 \
    RTIMES=8906 \
    RTRIE=8885 \
    RULUHAR=10600 \
    RX=8478 \
    Racute=340 \
    Rarrtl=10518 \
    Rcaron=344 \
    Rcedil=342 \
    Rho=929 \
    RightDownTeeVector=10589 \
    RightDownVectorBar=10581 \
    RightTeeVector=10587 \
    RightUpDownVector=10575 \
    RightUpTeeVector=10588 \
    RightUpVectorBar=10580 \
    RightVectorBar=10579 \
    Ropf=8477 \
    RoundImplies=10608 \
    Rscr=8475 \
    SACUTE=346 \
    SBQUO=8218 \
    SC=8827 \
    SCARON=352 \
    SCCUE=8829 \
    SCEDIL=350 \
    SCIRC=348 \
    SCNSIM=8937 \
    SCSIM=8831 \
    SDOT=8901 \
    SDOTB=8865 \
    SEARHK=10533 \
    SEARR=8664 \
    SECT=167 \
    SEMI=59 \
    SESWAR=10537 \
    SETMINUS=8726 \
    SEXT=10038 \
    SHARP=9839 \
    SHY=173 \
    SIGMA=931 \
    SIGMAF=962 \
    SIM=8764 \
    SIME=8771 \
    SIMNE=8774 \
    SIMRARR=10610 \
    SOL=47 \
    SPADES=9824 \
    SQCAP=8851 \
    SQCUP=8852 \
    SQSUB=8847 \
    SQSUBE=8849 \
    SQSUP=8848 \
    SQSUPE=8850 \
    STAR=9734 \
    STARF=9733 \
    SUB=8834 \
    SUBE=8838 \
    SUBNE=8842 \
    SUBRARR=10617 \
    SUM=8721 \
    SUNG=9834 \
    SUP=8835 \
    SUP1=185 \
    SUP2=178 \
    SUP3=179 \
    SUPE=8839 \
    SUPLARR=10619 \
    SUPNE=8843 \
    SWARHK=10534 \
    SWARR=8665 \
    SWNWAR=10538 \
    SZLIG=223 \
    Sacute=346 \
    Scaron=352 \
    Scedil=350 \
    Scirc=348 \
    Sigma=931 \
    Star=8902 \
    Sub=8912 \
    Sup=8913 \
    TAU=932 \
    TCARON=356 \
    TCEDIL=354 \
    THERE4=8756 \
    THETA=920 \
    THETASYM=977 \
    THINSP=8201 \
    THORN=222 \
    TILDE=732 \
    TIMES=215 \
    TIMESB=8864 \
    TOP=8868 \
    TPRIME=8244 \
    TRADE=8482 \
    TRIE=8796 \
    TSTROK=358 \
    Tau=932 \
    Tcaron=356 \
    Tcedil=354 \
    Theta=920 \
    Tstrok=358 \
    UACUTE=218 \
    UARR=8657 \
    UARROCIR=10569 \
    UBREVE=364 \
    UCIRC=219 \
    UDARR=8645 \
    UDBLAC=368 \
    UDHAR=10606 \
    UFISHT=10622 \
    UGRAVE=217 \
    UHAR=10595 \
    UHARL=8639 \
    UHARR=8638 \
    UMACR=362 \
    UML=168 \
    UOGON=370 \
    UPARROWBAR=10514 \
    UPLUS=8846 \
    UPSIH=978 \
    UPSILON=933 \
    URING=366 \
    UTDOT=8944 \
    UTILDE=360 \
    UUARR=8648 \
    UUML=220 \
    Uacute=218 \
    Uarrocir=10569 \
    Ubreve=364 \
    Ucirc=219 \
    Udblac=368 \
    Ugrave=217 \
    Umacr=362 \
    Uogon=370 \
    UpArrowBar=10514 \
    Upsilon=933 \
    Uring=366 \
    Utilde=360 \
    Uuml=220 \
    VARR=8661 \
    VDASH=8866 \
    VDash=8875 \
    VEEBAR=8891 \
    VEEEQ=8794 \
    VELLIP=8942 \
    VERT=124 \
    VERTICALSEPARATOR=10072 \
    VLTRI=8882 \
    VRTRI=8883 \
    VVDASH=8874 \
    Vdash=8873 \
    Vert=8214 \
    VerticalSeparator=10072 \
    Vvdash=8874 \
    WCIRC=372 \
    WEDGEQ=8793 \
    WEIERP=8472 \
    WREATH=8768 \
    Wcirc=372 \
    XCAP=8898 \
    XCUP=8899 \
    XHARR=10231 \
    XI=926 \
    XLARR=10229 \
    XMAP=10236 \
    XNIS=8955 \
    XRARR=10230 \
    XVEE=8897 \
    XWEDGE=8896 \
    Xi=926 \
    YACUTE=221 \
    YCIRC=374 \
    YEN=165 \
    YUML=255 \
    Yacute=221 \
    Ycirc=374 \
    Yuml=376 \
    ZACUTE=377 \
    ZCARON=381 \
    ZDOT=379 \
    ZETA=918 \
    ZFR=8488 \
    ZIGLARR=8668 \
    ZIGRARR=8669 \
    ZOPF=8484 \
    ZWJ=8205 \
    ZWNJ=8204 \
    Zacute=377 \
    Zcaron=381 \
    Zdot=379 \
    Zeta=918 \
    Zfr=8488 \
    Zopf=8484 \
    aacute=225 \
    abreve=259 \
    ac=8766 \
    acd=8767 \
    acirc=226 \
    acute=180 \
    aelig=230 \
    agrave=224 \
    alefsym=8501 \
    alpha=945 \
    amacr=257 \
    amp=38 \
    and=8743 \
    ang=8736 \
    angmsd=8737 \
    angrt=8735 \
    angrtvb=8894 \
    angsph=8738 \
    aogon=261 \
    apid=8779 \
    apos=39 \
    approxeq=8778 \
    aring=229 \
    ast=42 \
    asymp=8776 \
    asympeq=8781 \
    atilde=227 \
    auml=228 \
    awconint=8755 \
    barvee=8893 \
    bcong=8780 \
    bdquo=8222 \
    because=8757 \
    bernou=8492 \
    beta=946 \
    beth=8502 \
    between=8812 \
    bowtie=8904 \
    bprime=8245 \
    brvbar=166 \
    bsemi=8271 \
    bsim=8765 \
    bsime=8909 \
    bsol=92 \
    bull=8226 \
    bump=8782 \
    bumpe=8783 \
    cacute=263 \
    cap=8745 \
    caret=8257 \
    ccaron=269 \
    ccedil=231 \
    ccirc=265 \
    cconint=8752 \
    cdot=267 \
    cedil=184 \
    cent=162 \
    cfr=120096 \
    check=10003 \
    chi=967 \
    circ=710 \
    cire=8791 \
    clubs=9827 \
    colon=58 \
    colone=8788 \
    comma=44 \
    commat=64 \
    comp=8705 \
    compfn=8728 \
    cong=8773 \
    conint=8750 \
    copf=120148 \
    coprod=8720 \
    copy=169 \
    copysr=8471 \
    cross=10007 \
    ctdot=8943 \
    cudarrl=10552 \
    cudarrr=10549 \
    cuepr=8926 \
    cuesc=8927 \
    cularrp=10557 \
    cup=8746 \
    cupdot=8845 \
    curarrm=10556 \
    curren=164 \
    cuvee=8910 \
    cuwed=8911 \
    cwconint=8754 \
    cwint=8753 \
    dArr=8659 \
    dHar=10597 \
    dagger=8224 \
    daleth=8504 \
    darr=8595 \
    dashv=8867 \
    dcaron=271 \
    dd=8518 \
    ddarr=8650 \
    ddotrahd=10513 \
    deg=176 \
    delta=948 \
    dfisht=10623 \
    dhar=10597 \
    dharl=8643 \
    dharr=8642 \
    diamond=8900 \
    diams=9830 \
    disin=8946 \
    divide=247 \
    divonx=8903 \
    dollar=36 \
    downarrowbar=10515 \
    downbreve=785 \
    downleftrightvector=10576 \
    downleftteevector=10590 \
    downleftvectorbar=10582 \
    downrightteevector=10591 \
    downrightvectorbar=10583 \
    dstrok=273 \
    dtdot=8945 \
    duarr=8693 \
    duhar=10607 \
    dzigrarr=10239 \
    eDot=8785 \
    eacute=233 \
    ecaron=283 \
    ecir=8790 \
    ecirc=234 \
    ecolon=8789 \
    edot=279 \
    ee=8519 \
    efDot=8786 \
    efdot=8786 \
    egrave=232 \
    ell=8467 \
    emacr=275 \
    empty=8709 \
    emsp=8195 \
    eng=331 \
    ensp=8194 \
    eogon=281 \
    epar=8917 \
    epsilon=949 \
    equals=61 \
    equest=8799 \
    equiv=8801 \
    erDot=8787 \
    erarr=10609 \
    erdot=8787 \
    escr=8495 \
    esdot=8784 \
    esim=8770 \
    eta=951 \
    eth=240 \
    euml=235 \
    excl=33 \
    exist=8707 \
    female=9792 \
    flat=9837 \
    fnof=402 \
    forall=8704 \
    fork=8916 \
    frac12=189 \
    frac13=8531 \
    frac14=188 \
    frac15=8533 \
    frac16=8537 \
    frac18=8539 \
    frac23=8532 \
    frac25=8534 \
    frac34=190 \
    frac35=8535 \
    frac38=8540 \
    frac45=8536 \
    frac56=8538 \
    frac58=8541 \
    frac78=8542 \
    frasl=8260 \
    fscr=119995 \
    gE=8807 \
    gamma=947 \
    gbreve=287 \
    gcedil=290 \
    gcirc=285 \
    gdot=289 \
    ge=8805 \
    gel=8923 \
    gg=8811 \
    gimel=8503 \
    gl=8823 \
    gnE=8809 \
    gne=10888 \
    gnsim=8935 \
    grave=96 \
    gscr=8458 \
    gsim=8819 \
    gt=62 \
    gtdot=8919 \
    gtrarr=10616 \
    hArr=8660 \
    hamilt=8459 \
    harr=8596 \
    harrcir=10568 \
    hat=94 \
    hcirc=293 \
    hearts=9829 \
    hellip=8230 \
    hercon=8889 \
    hfr=120101 \
    hoarr=8703 \
    homtht=8763 \
    hopf=120153 \
    horbar=8213 \
    hstrok=295 \
    hybull=8259 \
    hyphen=8208 \
    iacute=237 \
    icirc=238 \
    idot=304 \
    iexcl=161 \
    igrave=236 \
    ii=8520 \
    iiint=8749 \
    iiota=8489 \
    ijlig=307 \
    imacr=299 \
    image=8465 \
    imath=305 \
    imof=8887 \
    incare=8453 \
    infin=8734 \
    int=8747 \
    intcal=8890 \
    iogon=303 \
    iota=953 \
    iquest=191 \
    iscr=119998 \
    isin=8712 \
    isinE=8953 \
    isindot=8949 \
    isine=8953 \
    isins=8948 \
    isinsv=8947 \
    itilde=297 \
    iuml=239 \
    jcirc=309 \
    kappa=954 \
    kcedil=311 \
    kgreen=312 \
    lAarr=8666 \
    lArr=8656 \
    lAtail=10523 \
    lBarr=10510 \
    lE=8806 \
    lHar=10594 \
    laarr=8666 \
    lacute=314 \
    lambda=955 \
    lang=10216 \
    laquo=171 \
    larr=8592 \
    larrb=8676 \
    larrbfs=10527 \
    larrfs=10525 \
    larrpl=10553 \
    larrsim=10611 \
    latail=10521 \
    lbarr=10508 \
    lbbrk=10098 \
    lbrace=123 \
    lbrack=91 \
    lcaron=318 \
    lcedil=316 \
    lceil=8968 \
    ldca=10550 \
    ldquo=8220 \
    ldrdhar=10599 \
    ldrushar=10571 \
    le=8804 \
    leftdownteevector=10593 \
    leftdownvectorbar=10585 \
    leftteevector=10586 \
    leftupdownvector=10577 \
    leftupteevector=10592 \
    leftupvectorbar=10584 \
    leftvectorbar=10578 \
    leg=8922 \
    lfisht=10620 \
    lfloor=8970 \
    lg=8822 \
    lhar=10594 \
    lhard=8637 \
    lharu=8636 \
    lharul=10602 \
    ll=8810 \
    llarr=8647 \
    llhard=10603 \
    lmidot=320 \
    lnE=8808 \
    lne=10887 \
    lnsim=8934 \
    loarr=8701 \
    lowast=8727 \
    lowbar=95 \
    loz=9674 \
    lpar=40 \
    lrarr=8646 \
    lrhar=8651 \
    lrhard=10605 \
    lrm=8206 \
    lrtri=8895 \
    lsaquo=8249 \
    lscr=120001 \
    lsim=8818 \
    lsquo=8216 \
    lstrok=322 \
    lt=60 \
    ltdot=8918 \
    lthree=8907 \
    ltimes=8905 \
    ltlarr=10614 \
    ltrie=8884 \
    lurdshar=10570 \
    luruhar=10598 \
    mDDot=8762 \
    macr=175 \
    male=9794 \
    malt=10016 \
    map=8614 \
    mdash=8212 \
    mddot=8762 \
    mho=8487 \
    micro=181 \
    mid=8739 \
    middot=183 \
    minus=8722 \
    minusb=8863 \
    minusd=8760 \
    mnplus=8723 \
    models=8871 \
    mscr=120002 \
    mu=956 \
    mumap=8888 \
    nVDash=8879 \
    nVdash=8878 \
    nabla=8711 \
    nacute=324 \
    nap=8777 \
    napos=329 \
    natural=9838 \
    nbsp=160 \
    ncaron=328 \
    ncedil=326 \
    ncong=8775 \
    ndash=8211 \
    ne=8800 \
    neArr=8663 \
    nearhk=10532 \
    nearr=8599 \
    nequiv=8802 \
    nesear=10536 \
    nexist=8708 \
    nge=8817 \
    ngsim=8821 \
    ngt=8815 \
    nhArr=8654 \
    nharr=8622 \
    ni=8715 \
    nis=8956 \
    nisd=8954 \
    nlArr=8653 \
    nlarr=8602 \
    nldr=8229 \
    nle=8816 \
    nlsim=8820 \
    nlt=8814 \
    nltri=8938 \
    nltrie=8940 \
    nmid=8740 \
    nopf=120159 \
    not=172 \
    notcupcap=8813 \
    notin=8713 \
    notinvb=8951 \
    notinvc=8950 \
    notni=8716 \
    notnivb=8958 \
    notnivc=8957 \
    npar=8742 \
    npr=8832 \
    nprcue=8928 \
    nrArr=8655 \
    nrarr=8603 \
    nrtri=8939 \
    nrtrie=8941 \
    nsc=8833 \
    nsccue=8929 \
    nsim=8769 \
    nsime=8772 \
    nsqsube=8930 \
    nsqsupe=8931 \
    nsub=8836 \
    nsube=8840 \
    nsup=8837 \
    nsupe=8841 \
    ntgl=8825 \
    ntilde=241 \
    ntlg=8824 \
    nu=957 \
    num=35 \
    numero=8470 \
    nvDash=8877 \
    nvHarr=10500 \
    nvdash=8876 \
    nvharr=10500 \
    nvlArr=10498 \
    nvlarr=10498 \
    nvrArr=10499 \
    nvrarr=10499 \
    nwArr=8662 \
    nwarhk=10531 \
    nwarr=8598 \
    nwnear=10535 \
    oacute=243 \
    oast=8859 \
    ocir=8858 \
    ocirc=244 \
    odash=8861 \
    odblac=337 \
    odot=8857 \
    oelig=339 \
    ograve=242 \
    olarr=8634 \
    oline=8254 \
    omacr=333 \
    omega=969 \
    omicron=959 \
    ominus=8854 \
    oplus=8853 \
    or=8744 \
    orarr=8635 \
    ordf=170 \
    ordm=186 \
    origof=8886 \
    oscr=8500 \
    oslash=248 \
    osol=8856 \
    otilde=245 \
    otimes=8855 \
    ouml=246 \
    para=182 \
    parallel=8741 \
    part=8706 \
    percnt=37 \
    period=46 \
    permil=8240 \
    perp=8869 \
    pertenk=8241 \
    phi=966 \
    phone=9742 \
    pi=960 \
    piv=982 \
    planck=8463 \
    planckh=8462 \
    plus=43 \
    plusb=8862 \
    plusdo=8724 \
    plusmn=177 \
    popf=120161 \
    pound=163 \
    pr=8826 \
    prcue=8828 \
    prime=8242 \
    prnsim=8936 \
    prod=8719 \
    prop=8733 \
    prsim=8830 \
    prurel=8880 \
    psi=968 \
    qopf=120162 \
    qprime=8279 \
    quest=63 \
    quot=34 \
    rAarr=8667 \
    rArr=8658 \
    rAtail=10524 \
    rBarr=10511 \
    rHar=10596 \
    raarr=8667 \
    racute=341 \
    radic=8730 \
    rang=10217 \
    raquo=187 \
    rarr=8594 \
    rarrap=10613 \
    rarrb=8677 \
    rarrbfs=10528 \
    rarrfs=10526 \
    rarrpl=10565 \
    rarrsim=10612 \
    rarrtl=8611 \
    ratail=10522 \
    ratio=8758 \
    rbarr=10509 \
    rbbrk=10099 \
    rbrace=125 \
    rbrack=93 \
    rcaron=345 \
    rcedil=343 \
    rceil=8969 \
    rdca=10551 \
    rdldhar=10601 \
    rdquo=8221 \
    real=8476 \
    reg=174 \
    rfisht=10621 \
    rfloor=8971 \
    rhar=10596 \
    rhard=8641 \
    rharu=8640 \
    rharul=10604 \
    rho=961 \
    rightdownteevector=10589 \
    rightdownvectorbar=10581 \
    rightteevector=10587 \
    rightupdownvector=10575 \
    rightupteevector=10588 \
    rightupvectorbar=10580 \
    rightvectorbar=10579 \
    rlarr=8644 \
    rlhar=8652 \
    rlm=8207 \
    roarr=8702 \
    ropf=120163 \
    roundimplies=10608 \
    rpar=41 \
    rrarr=8649 \
    rsaquo=8250 \
    rscr=120007 \
    rsquo=8217 \
    rthree=8908 \
    rtimes=8906 \
    rtrie=8885 \
    ruluhar=10600 \
    rx=8478 \
    sacute=347 \
    sbquo=8218 \
    sc=8827 \
    scaron=353 \
    sccue=8829 \
    scedil=351 \
    scirc=349 \
    scnsim=8937 \
    scsim=8831 \
    sdot=8901 \
    sdotb=8865 \
    seArr=8664 \
    searhk=10533 \
    searr=8600 \
    sect=167 \
    semi=59 \
    seswar=10537 \
    setminus=8726 \
    sext=10038 \
    sharp=9839 \
    shy=173 \
    sigma=963 \
    sigmaf=962 \
    sim=8764 \
    sime=8771 \
    simne=8774 \
    simrarr=10610 \
    sol=47 \
    spades=9824 \
    sqcap=8851 \
    sqcup=8852 \
    sqsub=8847 \
    sqsube=8849 \
    sqsup=8848 \
    sqsupe=8850 \
    star=9734 \
    starf=9733 \
    sub=8834 \
    sube=8838 \
    subne=8842 \
    subrarr=10617 \
    sum=8721 \
    sung=9834 \
    sup=8835 \
    sup1=185 \
    sup2=178 \
    sup3=179 \
    supe=8839 \
    suplarr=10619 \
    supne=8843 \
    swArr=8665 \
    swarhk=10534 \
    swarr=8601 \
    swnwar=10538 \
    szlig=223 \
    tau=964 \
    tcaron=357 \
    tcedil=355 \
    there4=8756 \
    theta=952 \
    thetasym=977 \
    thinsp=8201 \
    thorn=254 \
    tilde=732 \
    times=215 \
    timesb=8864 \
    top=8868 \
    tprime=8244 \
    trade=8482 \
    trie=8796 \
    tstrok=359 \
    uArr=8657 \
    uHar=10595 \
    uacute=250 \
    uarr=8593 \
    uarrocir=10569 \
    ubreve=365 \
    ucirc=251 \
    udarr=8645 \
    udblac=369 \
    udhar=10606 \
    ufisht=10622 \
    ugrave=249 \
    uhar=10595 \
    uharl=8639 \
    uharr=8638 \
    umacr=363 \
    uml=168 \
    uogon=371 \
    uparrowbar=10514 \
    uplus=8846 \
    upsih=978 \
    upsilon=965 \
    uring=367 \
    utdot=8944 \
    utilde=361 \
    uuarr=8648 \
    uuml=252 \
    vArr=8661 \
    vDash=8872 \
    varr=8597 \
    vdash=8866 \
    veebar=8891 \
    veeeq=8794 \
    vellip=8942 \
    vert=124 \
    verticalseparator=10072 \
    vltri=8882 \
    vrtri=8883 \
    vvdash=8874 \
    wcirc=373 \
    wedgeq=8793 \
    weierp=8472 \
    wreath=8768 \
    xcap=8898 \
    xcup=8899 \
    xhArr=10234 \
    xharr=10231 \
    xi=958 \
    xlArr=10232 \
    xlarr=10229 \
    xmap=10236 \
    xnis=8955 \
    xrArr=10233 \
    xrarr=10230 \
    xvee=8897 \
    xwedge=8896 \
    yacute=253 \
    ycirc=375 \
    yen=165 \
    yuml=255 \
    zacute=378 \
    zcaron=382 \
    zdot=380 \
    zeta=950 \
    zfr=120119 \
    ziglarr=8668 \
    zigrarr=8669 \
    zopf=120171 \
    zwj=8205 \
    zwnj=8204";

/// Decodes `&#38;` / `&#x26;` style references, given the text between the
/// `&` and the `;`, the way the HTML tokenizer's numeric character reference
/// states do.
///
/// Values that name no character — zero, a UTF-16 surrogate, or anything past
/// U+10FFFF — become U+FFFD rather than an error, and the C1 control range is
/// read as Windows-1252, because that is what legacy content means by it:
/// `&#151;` is an em dash. Malformed references (`&#;`, `&#x;`, `&#-1;`) are
/// errors, and the caller leaves them as literal text.
fn match_numeric_entity(what: &str) -> Result<u32, String> {
    let Some(digits) = what.strip_prefix('#') else {
        return Err("unknown html entity".into());
    };
    let (radix, digits) = match digits.strip_prefix(['x', 'X']) {
        Some(hex) => (16, hex),
        None => (10, digits),
    };
    if digits.is_empty() {
        return Err("Numeric html entity has no digits".into());
    }
    // Saturate rather than overflow: anything past U+10FFFF is U+FFFD, so a
    // 40-digit reference must land there too, not in an error and not wrapped.
    let mut value = 0u32;
    for digit in digits.chars() {
        let Some(digit) = digit.to_digit(radix) else {
            return Err("Cannot parse numeric html entity".into());
        };
        value = value.saturating_mul(radix).saturating_add(digit);
    }
    Ok(match value {
        0 | 0xD800..=0xDFFF => 0xFFFD,
        v if v > 0x10FFFF => 0xFFFD,
        0x80 => 0x20AC,
        0x82 => 0x201A,
        0x83 => 0x0192,
        0x84 => 0x201E,
        0x85 => 0x2026,
        0x86 => 0x2020,
        0x87 => 0x2021,
        0x88 => 0x02C6,
        0x89 => 0x2030,
        0x8A => 0x0160,
        0x8B => 0x2039,
        0x8C => 0x0152,
        0x8E => 0x017D,
        0x91 => 0x2018,
        0x92 => 0x2019,
        0x93 => 0x201C,
        0x94 => 0x201D,
        0x95 => 0x2022,
        0x96 => 0x2013,
        0x97 => 0x2014,
        0x98 => 0x02DC,
        0x99 => 0x2122,
        0x9A => 0x0161,
        0x9B => 0x203A,
        0x9C => 0x0153,
        0x9E => 0x017E,
        0x9F => 0x0178,
        v => v,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Concatenated text of every text node, in document order.
    fn text_of(body: &str) -> String {
        let doc = parse_html(body, &mut None, InternLiveId::No);
        let mut walker = doc.new_walker();
        let mut out = String::new();
        while !walker.done() {
            if let Some(text) = walker.text() {
                out.push_str(text);
            }
            walker.walk();
        }
        out
    }

    /// Every node's byte range must be in bounds, ordered, and on a char
    /// boundary of `decoded`, and `all_ws` must match the text it describes.
    fn assert_nodes_consistent(body: &str) {
        let doc = parse_html(body, &mut None, InternLiveId::No);
        let mut highest_text_end = 0;
        for (i, node) in doc.nodes.iter().enumerate() {
            let (start, end) = match node {
                HtmlNode::Text { start, end, .. } | HtmlNode::Attribute { start, end, .. } => {
                    (*start, *end)
                }
                _ => continue,
            };
            assert!(start <= end, "{body:?}: node {i} has start {start} > end {end}");
            assert!(
                end <= doc.decoded.len(),
                "{body:?}: node {i} ends at {end}, past decoded len {}",
                doc.decoded.len()
            );
            assert!(
                doc.decoded.is_char_boundary(start) && doc.decoded.is_char_boundary(end),
                "{body:?}: node {i} range {start}..{end} splits a character"
            );
            if let HtmlNode::Text { all_ws, .. } = node {
                let really_all_ws = doc.decoded[start..end].chars().all(is_html_whitespace);
                assert_eq!(
                    *all_ws, really_all_ws,
                    "{body:?}: node {i} all_ws={all_ws} but text is {:?}",
                    &doc.decoded[start..end]
                );
                assert!(
                    start >= highest_text_end,
                    "{body:?}: node {i} overlaps an earlier text node"
                );
                highest_text_end = end;
            }
        }
    }

    /// Numeric character references that do not name a Unicode scalar value
    /// used to reach `char::from_u32(..).unwrap()` and abort the process. Any
    /// of these is reachable from a hostile chat message. The tokenizer's
    /// rule is U+FFFD for a value that names no character, and literal text
    /// for a reference that is not well-formed at all.
    #[test]
    fn numeric_entities_follow_the_tokenizer_rules() {
        for body in [
            "&#xD800;",           // high surrogate
            "&#xDFFF;",           // low surrogate
            "&#55296;",           // the same, in decimal
            "&#x110000;",         // one past the last scalar value
            "&#99999999999999;",  // overflows every integer width
            "&#0;",
        ] {
            assert_eq!(text_of(body), "\u{fffd}", "{body:?}");
            assert_nodes_consistent(body);
        }
        for body in ["&#-1;", "&#x-1;", "&#;", "&#x;", "&#xZZ;"] {
            assert_eq!(text_of(body), body, "{body:?} should survive as literal text");
            assert_nodes_consistent(body);
        }
        // a reference ends at the first non-digit whether or not `;` follows
        assert_eq!(text_of("&#38 b"), "& b");
        assert_eq!(text_of("&#38<b>x</b>"), "&x");
        assert_eq!(text_of("&#x26z"), "&z");
        assert_eq!(text_of("&#12a;"), " a;"); // U+000C, collapsed like any whitespace
        assert_eq!(text_of("<pre>&#12a;</pre>"), "\u{c}a;");
        assert_eq!(text_of("a&#38"), "a&");
        assert_eq!(text_of("&#x26"), "&");
        // an unquoted attribute value too
        let doc = parse_html("<a href=x&#38y>t</a>", &mut None, InternLiveId::No);
        let mut walker = doc.new_walker();
        while !walker.done() && walker.open_tag_lc().is_none() {
            walker.walk();
        }
        assert_eq!(walker.find_attr_lc(live_id!(href)), Some("x&y"));
        // and there is no length limit: forty digits saturate to U+FFFD
        assert_eq!(text_of("&#1111111111111111111111111111111111111111;"), "\u{fffd}");
        assert_eq!(text_of("&#00000000000000000000000000000038;"), "&");
        // the C1 range is read as Windows-1252, which is what legacy content
        // means by it
        assert_eq!(text_of("&#151;"), "\u{2014}");
        assert_eq!(text_of("&#x96;"), "\u{2013}");
        assert_eq!(text_of("&#146;"), "\u{2019}");
        assert_eq!(text_of("&#128;"), "\u{20ac}");
        // and a decoded space collapses like a literal one
        assert_eq!(text_of("a &#32; b"), "a b");
        assert_eq!(text_of("a&#32;&#32;b"), "a b");
        assert_eq!(text_of("<pre>a&#32;&#32;b</pre>"), "a  b");
    }

    /// A `&` that never terminates must not stay pending across a tag or a
    /// closing quote: a later `;` would truncate `decoded` and retroactively
    /// invalidate the byte ranges of nodes already emitted.
    #[test]
    fn an_unterminated_entity_does_not_span_a_tag_boundary() {
        for body in [
            "<p>&am<b>p;</b></p>",
            "<p>&am</p><b>p;</b>",
            "&<>;",
            "&#<>1;",
            "<a href='&am'>p;</a>",
            "<a href=\"&am\">p;</a>",
            "<a href=&am>p;</a>",
        ] {
            assert_nodes_consistent(body);
        }
        assert_eq!(text_of("<p>&am<b>p;</b></p>"), "&amp;");
    }

    /// `&;` is not an entity. It decoded to `‰` because the table carried an
    /// empty-string key where `permil` belonged.
    #[test]
    fn an_empty_entity_name_is_not_an_entity() {
        assert_eq!(text_of("&;"), "&;");
        assert_eq!(match_entity("").is_err(), true);
        assert_eq!(text_of("&permil;"), "\u{2030}");
    }

    /// `NAMED_ENTITIES` is binary searched, so every entry must be
    /// `name=value` with an alphanumeric name, in strictly ascending byte
    /// order: then each one is found and nothing between them is.
    #[test]
    fn named_entity_table_is_sorted_and_every_entry_is_found() {
        let mut prev = "";
        let mut longest = 0;
        let mut count = 0;
        for entry in NAMED_ENTITIES.split(' ') {
            let (name, value) = entry.split_once('=').unwrap();
            assert!(!name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric()), "{entry:?}");
            assert!(prev < name, "{prev:?} before {name:?}");
            let value: u32 = value.parse().unwrap();
            assert!(char::from_u32(value).is_some(), "{entry:?}");
            assert_eq!(match_entity(name), Ok(value), "{name:?}");
            longest = longest.max(name.len());
            prev = name;
            count += 1;
        }
        assert_eq!(count, 1509);
        // The tokenizer stops scanning a name at this length.
        assert_eq!(longest, "DownLeftRightVector".len());
        for (name, value) in [("AACUTE", 193), ("AMP", 38), ("amp", 38), ("nbsp", 160), ("DownLeftRightVector", 10576), ("zwnj", 8204)] {
            assert_eq!(match_entity(name), Ok(value), "{name:?}");
        }
        for miss in ["A", "Amp", "a", "am", "ampx", "AEli", "zwnjz", "zzz", "0", "{", "~", " ", "=", "amp=38", "AElig=198 AMP"] {
            assert!(match_entity(miss).is_err(), "{miss:?}");
        }
    }

    /// The table was generated by folding names case-insensitively, so every
    /// entity whose name differs from another only by case took the other's
    /// code point: `&eacute;` rendered `É`, `&alpha;` rendered `Α`.
    #[test]
    fn case_distinct_entities_keep_their_own_code_points() {
        for (body, expected) in [
            ("&aacute;", "\u{e1}"),
            ("&Aacute;", "\u{c1}"),
            ("&eacute;", "\u{e9}"),
            ("&Eacute;", "\u{c9}"),
            ("&alpha;", "\u{3b1}"),
            ("&Alpha;", "\u{391}"),
            ("&omega;", "\u{3c9}"),
            ("&Omega;", "\u{3a9}"),
            ("&larr;", "\u{2190}"),
            ("&lArr;", "\u{21d0}"),
            ("&rarr;", "\u{2192}"),
            ("&rArr;", "\u{21d2}"),
            ("&copf;", "\u{1d554}"),
            ("&Copf;", "\u{2102}"),
        ] {
            assert_eq!(text_of(body), expected, "{body:?}");
        }
    }

    /// `Igrave`/`Icirc`/`Iuml` had been transcribed as `Lgrave`/`Lcirc`/`Luml`,
    /// and `Iacute` was missing outright.
    #[test]
    fn capital_i_accents_are_reachable() {
        assert_eq!(text_of("&Igrave;"), "\u{cc}");
        assert_eq!(text_of("&Iacute;"), "\u{cd}");
        assert_eq!(text_of("&Icirc;"), "\u{ce}");
        assert_eq!(text_of("&Iuml;"), "\u{cf}");
        // the invented l-accent spellings are not entities
        assert_eq!(text_of("&Lgrave;"), "&Lgrave;");
        assert_eq!(text_of("&lcirc;"), "&lcirc;");
    }

    /// Entities that already worked must keep working.
    #[test]
    fn common_entities_are_unchanged() {
        for (body, expected) in [
            ("&amp;", "&"),
            ("&lt;", "<"),
            ("&gt;", ">"),
            ("&quot;", "\""),
            ("&apos;", "'"),
            ("&nbsp;", "\u{a0}"),
            ("&mdash;", "\u{2014}"),
            ("&hellip;", "\u{2026}"),
            ("&#38;", "&"),
            ("&#x26;", "&"),
            ("&#X26;", "&"),
            ("&amp;lt;", "&lt;"),
            ("&notanentity;", "&notanentity;"),
            ("&DownLeftRightVector;", "\u{2950}"),
        ] {
            assert_eq!(text_of(body), expected, "{body:?}");
        }
    }

    /// `<pre>` and `<code>` keep their whitespace. A single flag meant any
    /// nested tag cancelled that for the rest of the element, so a
    /// syntax-highlighted code block lost its indentation.
    #[test]
    fn whitespace_is_preserved_for_the_whole_pre_element() {
        assert_eq!(text_of("<pre>a    b</pre>"), "a    b");
        assert_eq!(
            text_of("<pre>a    <b>b    b</b>    c</pre>"),
            "a    b    b    c"
        );
        assert_eq!(
            text_of("<pre><code><span>fn</span>  main()</code></pre>"),
            "fn  main()"
        );
        assert_eq!(text_of("<pre><code>x\n    y</code></pre>"), "x\n    y");
        // and collapsing resumes once the element closes
        assert_eq!(text_of("<pre>a  b</pre>c    d"), "a  bc d");
        assert_eq!(text_of("<p>a    b</p>"), "a b");
    }

    /// A void element written without a slash emits an open tag and no close
    /// tag. Counting every open tag as a nesting level therefore left the
    /// depth permanently unbalanced and swallowed the rest of the document.
    #[test]
    fn jump_to_close_steps_over_void_elements() {
        fn tail_after_first_element(body: &str) -> String {
            let doc = parse_html(body, &mut None, InternLiveId::No);
            let mut walker = doc.new_walker();
            while !walker.done() && walker.open_tag_lc().is_none() {
                walker.walk();
            }
            walker.jump_to_close();
            let mut out = String::new();
            while !walker.done() {
                if let Some(text) = walker.text() {
                    out.push_str(text);
                }
                walker.walk();
            }
            out
        }
        assert_eq!(tail_after_first_element("<div><b>x</b></div>AFTER"), "AFTER");
        assert_eq!(tail_after_first_element("<div><br>x</div>AFTER"), "AFTER");
        assert_eq!(tail_after_first_element("<div><br/>x</div>AFTER"), "AFTER");
        assert_eq!(
            tail_after_first_element("<a href='u'><img src='i'>caption</a>AFTER"),
            "AFTER"
        );
        assert_eq!(tail_after_first_element("<b>x<b>y</b>z</b>AFTER"), "AFTER");
        // an element with no close tag of its own leaves the walker where it
        // is, so the caller still sees everything that follows
        assert_eq!(tail_after_first_element("<img src='i'>AFTER"), "AFTER");
        assert_eq!(tail_after_first_element("<p>unclosed"), "unclosed");
    }

    /// Unquoted attribute values were the only value form that never decoded
    /// entities, and a value beginning with a multi-byte character recorded a
    /// byte range that split that character.
    #[test]
    fn unquoted_attribute_values_are_decoded_and_stay_on_char_boundaries() {
        fn href(body: &str) -> Option<String> {
            let doc = parse_html(body, &mut None, InternLiveId::No);
            let mut walker = doc.new_walker();
            while !walker.done() && walker.open_tag_lc().is_none() {
                walker.walk();
            }
            walker.find_attr_lc(live_id!(href)).map(str::to_string)
        }
        assert_eq!(href("<a href=a&amp;b>t</a>").as_deref(), Some("a&b"));
        assert_eq!(href("<a href=&amp;x>t</a>").as_deref(), Some("&x"));
        assert_eq!(href("<a href=\"a&amp;b\">t</a>").as_deref(), Some("a&b"));
        assert_eq!(href("<a href='a&amp;b'>t</a>").as_deref(), Some("a&b"));
        assert_eq!(href("<a href=émile>t</a>").as_deref(), Some("émile"));
        assert_nodes_consistent("<a href=émile>t</a>");
        assert_nodes_consistent("<a href=漢字 title=🙂>t</a>");
    }

    /// `<a href=>` took `>` as the first character of the value, so the tag
    /// never closed and its content leaked out as literal text.
    #[test]
    fn an_empty_unquoted_attribute_value_still_closes_the_tag() {
        assert_eq!(text_of("<a href=>hello</a><p>after</p>"), "helloafter");
        let doc = parse_html("<a href=>hello</a>", &mut None, InternLiveId::No);
        let mut walker = doc.new_walker();
        while !walker.done() && walker.open_tag_lc().is_none() {
            walker.walk();
        }
        assert_eq!(walker.find_attr_lc(live_id!(href)), Some(""));
    }

    /// The parser emits a zero-length text node in front of every tag, so
    /// `find_text` reported no text for any element whose content starts with
    /// markup, and `find_tag_text` missed any tag carrying an attribute.
    #[test]
    fn text_lookups_skip_parser_artifacts() {
        let doc = parse_html("<a href='x'><b>label</b></a>", &mut None, InternLiveId::No);
        let mut walker = doc.new_walker();
        while !walker.done() && walker.open_tag_lc() != Some(live_id!(a)) {
            walker.walk();
        }
        assert_eq!(walker.find_text(), Some("label"));

        let doc = parse_html("<p class='x'>Hello</p>", &mut None, InternLiveId::No);
        assert_eq!(doc.new_walker().find_tag_text(live_id!(p)), Some("Hello"));
        // tag names are case-insensitive
        let doc = parse_html("<P>Hello</P>", &mut None, InternLiveId::No);
        assert_eq!(doc.new_walker().find_tag_text(live_id!(p)), Some("Hello"));
    }

    /// Whitespace introduced by an entity has to leave `all_ws` describing the
    /// text that is actually there.
    /// HTML's whitespace set is the five ASCII characters, not Unicode's.
    /// Treating U+00A0 and U+3000 as collapsible ate `&nbsp;` runs and the
    /// full-width spaces in CJK text.
    #[test]
    fn only_ascii_whitespace_collapses() {
        assert_eq!(text_of("<p>a&nbsp; b</p>"), "a\u{a0} b");
        assert_eq!(text_of("<p>&nbsp;&nbsp;</p>"), "\u{a0}\u{a0}");
        assert_eq!(text_of("<p>\u{3000}x\u{3000}</p>"), "\u{3000}x\u{3000}");
        assert_eq!(text_of("<p>a    b</p>"), "a b");
        assert_eq!(text_of("<p>a\t\n\r b</p>"), "a b");
        // a cell holding only &nbsp; is content, not collapsible whitespace
        let doc = parse_html("<td>&nbsp;</td>", &mut None, InternLiveId::No);
        let all_ws: Vec<bool> = doc.nodes.iter().filter_map(|n| match n {
            HtmlNode::Text { all_ws, start, end } if start != end => Some(*all_ws),
            _ => None,
        }).collect();
        assert_eq!(all_ws, vec![false]);
    }

    /// In an unquoted value a `/` is just another character, so unquoted URLs
    /// keep their path — and `<img src=x/>` is `src="x/"`, not a self-close.
    #[test]
    fn an_unquoted_value_keeps_its_slashes() {
        fn attr(body: &str, key: LiveId) -> Option<String> {
            let doc = parse_html(body, &mut None, InternLiveId::No);
            let mut walker = doc.new_walker();
            while !walker.done() && walker.open_tag_lc().is_none() {
                walker.walk();
            }
            walker.find_attr_lc(key).map(str::to_string)
        }
        assert_eq!(
            attr("<a href=http://example.com/page>x</a>", live_id!(href)).as_deref(),
            Some("http://example.com/page")
        );
        assert_eq!(text_of("<a href=http://example.com/page>x</a> rest"), "x rest");
        assert_eq!(attr("<img src=/media/pic.png>", live_id!(src)).as_deref(), Some("/media/pic.png"));
        assert_eq!(attr("<img src=x/>", live_id!(src)).as_deref(), Some("x/"));
        let doc = parse_html("<img src=x/>", &mut None, InternLiveId::No);
        assert!(!doc.nodes.iter().any(|n| matches!(n, HtmlNode::CloseTag { .. })));
        assert_eq!(attr("<a href=x/ y=2>t</a>", live_id!(href)).as_deref(), Some("x/"));
        // a quoted value followed by `/>` still self-closes a non-void
        // element, which the SVG parser relies on; a void element never has
        // a close tag, so `<img src="x"/>` and `<img src="x">` are one node
        let doc = parse_html("<path d=\"m\"/>", &mut None, InternLiveId::No);
        assert!(doc.nodes.iter().any(|n| matches!(n, HtmlNode::CloseTag { lc, .. } if *lc == live_id!(path))));
        let with_slash = parse_html("<img src=\"x\"/>", &mut None, InternLiveId::No);
        let without = parse_html("<img src=\"x\">", &mut None, InternLiveId::No);
        assert!(with_slash.nodes == without.nodes);
    }

    /// A `<` that cannot begin a tag is literal text, the way a browser
    /// treats it. Parsing it as an element used to consume the rest of the
    /// line as a tag name and attributes, and drop it.
    #[test]
    fn a_less_than_that_is_not_a_tag_stays_text() {
        assert_eq!(text_of("5<10 and 6<12"), "5<10 and 6<12");
        assert_eq!(text_of("a < b"), "a < b");
        assert_eq!(text_of("<>"), "<>");
        assert_eq!(text_of("<1a>x"), "<1a>x");
        assert_eq!(text_of("i <3 you"), "i <3 you");
        assert_eq!(text_of("<é>text"), "<é>text");
        // real tags still parse
        assert_eq!(text_of("<p>x</p>"), "x");
        assert_eq!(text_of("<P>x</P>"), "x");
        for body in ["5<10 and 6<12", "a < b", "<>", "<1a>x", "i <3 you", "<é>t"] {
            assert_nodes_consistent(body);
        }
    }

    /// Junk inside a tag is discarded up to its `>` instead of resuming text
    /// in the middle of it, which leaked the tag's own `>` into the output.
    #[test]
    fn malformed_tags_do_not_leak_their_markup_into_the_text() {
        assert_eq!(text_of("a</p x>b"), "ab");
        assert_eq!(text_of("<p>x</p junk>y"), "xy");
        assert_eq!(text_of("<p>x</p >y"), "xy");
        assert_eq!(text_of("<p>x</p/>y"), "xy");
        assert_eq!(text_of("<br/>ok"), "ok");
        assert_eq!(text_of("<a href=u>t</a>tail"), "ttail");
        for body in ["a</p x>b", "a<br/x>b", "</3 you", "a</ b", "a</>b"] {
            assert_nodes_consistent(body);
        }
    }

    /// The tokenizer's end-tag-open rules: `</` followed by a letter names an
    /// element, `</>` is dropped, and `</` followed by anything else opens a
    /// bogus comment that runs to the next `>`. That last one really does
    /// eat text — `i </3 u` renders as `i ` in a browser too.
    #[test]
    fn end_tag_open_follows_the_tokenizer() {
        assert_eq!(text_of("a</>b"), "ab");
        assert_eq!(text_of("i </3 u"), "i ");
        // and the bogus comment is not content, so the run collapses across it
        assert_eq!(text_of("i </3 u> x"), "i x");
        assert_eq!(text_of("a</ b>c"), "ac");
        // but `</` at the very end of input is text
        assert_eq!(text_of("a</"), "a</");
        assert_eq!(text_of("a<"), "a<");
    }

    /// `<a/b>` reads as `<a b>`: the slash was not a self-closing marker, so
    /// no close tag is synthesized and `b` is an attribute.
    #[test]
    fn a_stray_slash_in_a_start_tag_is_not_a_self_close() {
        let doc = parse_html("<a/b>x</a>", &mut None, InternLiveId::No);
        let closes = doc.nodes.iter().filter(|n| matches!(n, HtmlNode::CloseTag { .. })).count();
        assert_eq!(closes, 1, "only the explicit </a> closes anything");
        let mut walker = doc.new_walker();
        while !walker.done() && walker.open_tag_lc().is_none() {
            walker.walk();
        }
        assert_eq!(walker.find_attr_lc(live_id!(b)), Some(""));
        assert_eq!(text_of("a<br/x>b"), "ab");
        // a tag the input cuts off is dropped whole, as a browser drops it
        let doc = parse_html("<b>text<a href=\"x", &mut None, InternLiveId::No);
        let opens: Vec<_> = doc.nodes.iter().filter_map(|n| match n {
            HtmlNode::OpenTag { lc, .. } => Some(*lc),
            _ => None,
        }).collect();
        assert_eq!(opens, vec![live_id!(b)]);
        assert_eq!(text_of("<b>text<a href=\"x"), "text");
    }

    /// `<!-->` is a complete comment rather than the start of an
    /// unterminated one that eats the rest of the document.
    #[test]
    fn declarations_and_comments_do_not_swallow_the_document() {
        assert_eq!(text_of("5<10? yes"), "5<10? yes");
        assert_eq!(text_of("a<!-->b"), "ab");
        assert_eq!(text_of("a<!--->b"), "ab");
        assert_eq!(text_of("a<!----->b"), "ab");
        assert_eq!(text_of("a<!--c-->b"), "ab");
        assert_eq!(text_of("a<!--c--->b"), "ab");
        assert_eq!(text_of("a<!--c--!>b"), "ab");
        assert_eq!(text_of("a<!--c--!-->b"), "ab");
        assert_eq!(text_of("a<!-x>b"), "ab");
        assert_eq!(text_of("a<!DOCTYPE html>b"), "ab");
        assert_eq!(text_of("a<![CDATA[x]]>b"), "ab");
        assert_eq!(text_of("a<?xml version='1'?>b"), "ab");
        assert_eq!(text_of("a<?php echo 1 ?>b"), "ab");
        // a comment cut off by end of input takes nothing else with it
        assert_eq!(text_of("a<!-- unterminated"), "a");
    }

    /// The close of every element is resolved once, at parse time, with the
    /// same recovery a browser applies: a close tag ends the innermost open
    /// element of its name, anything left open inside ends with it, and a
    /// close tag that matches nothing is ignored.
    #[test]
    fn close_indices_follow_browser_recovery() {
        fn closes_of(body: &str) -> Vec<(LiveId, Option<LiveId>)> {
            let doc = parse_html(body, &mut None, InternLiveId::No);
            let mut walker = doc.new_walker();
            let mut out = Vec::new();
            while !walker.done() {
                if let Some(lc) = walker.open_tag_lc() {
                    let close = walker.close_index().map(|i| match &doc.nodes[i] {
                        HtmlNode::CloseTag { lc, .. } => *lc,
                        _ => unreachable!(),
                    });
                    out.push((lc, close));
                }
                walker.walk();
            }
            out
        }
        let (a, b, br, div, span) =
            (live_id!(a), live_id!(b), live_id!(br), live_id!(div), live_id!(span));
        assert_eq!(closes_of("<div><b>x</b></div>"), vec![(div, Some(div)), (b, Some(b))]);
        // a void element ends with its parent
        assert_eq!(closes_of("<div><br>x</div>"), vec![(div, Some(div)), (br, None)]);
        // a stray close tag matches nothing and is ignored, so `</a>` still
        // closes the link rather than being consumed by the `</span>`
        assert_eq!(
            closes_of("<div><a>x</span>y</a></div>"),
            vec![(div, Some(div)), (a, Some(a))]
        );
        // an unclosed element ends with its parent, or never
        assert_eq!(closes_of("<div><span>x</div>y"), vec![(div, Some(div)), (span, None)]);
        assert_eq!(closes_of("<p>unclosed"), vec![(live_id!(p), None)]);
        // same-name nesting resolves innermost-first
        assert_eq!(closes_of("<b>x<b>y</b>z</b>"), vec![(b, Some(b)), (b, Some(b))]);
        let doc = parse_html("<b>x<b>y</b>z</b>", &mut None, InternLiveId::No);
        let outer = doc.new_walker_with_index(1).close_index().unwrap();
        assert!(matches!(doc.nodes[outer], HtmlNode::CloseTag { .. }));
        assert_eq!(outer, doc.nodes.len() - 2);
    }

    /// `<pre>` and `<code>` are tracked as a stack: a stray `</code>` cannot
    /// cancel an enclosing `<pre>`, and `</pre>` closes a `<code>` left open
    /// inside it.
    #[test]
    fn whitespace_preservation_is_a_stack() {
        assert_eq!(text_of("<pre>a  </code>b  c</pre>d  e"), "a  b  cd e");
        assert_eq!(text_of("<pre><code>a  b</pre>c  d"), "a  bc d");
        assert_eq!(text_of("<code>a  <pre>b  c</code>d  e</pre>"), "a  b  cd e");
        assert_eq!(text_of("</pre>a  b"), "a b");
    }

    /// Where each element ends is resolved by the parser: past its own close
    /// tag, at the enclosing close tag that ended it, at the end of input,
    /// or — for a void element — just past its attributes.
    #[test]
    fn end_index_resolves_every_element() {
        fn ends(body: &str) -> Vec<(LiveId, Option<usize>, usize)> {
            let doc = parse_html(body, &mut None, InternLiveId::No);
            let mut out = Vec::new();
            let mut w = doc.new_walker();
            while !w.done() {
                if let Some(lc) = w.open_tag_lc() {
                    out.push((lc, w.close_index(), w.end_index().unwrap()));
                }
                w.walk();
            }
            out
        }
        fn close_of(body: &str, tag: LiveId) -> usize {
            let doc = parse_html(body, &mut None, InternLiveId::No);
            doc.nodes
                .iter()
                .position(|n| matches!(n, HtmlNode::CloseTag { lc, .. } if *lc == tag))
                .unwrap()
        }
        fn open_of(body: &str, tag: LiveId) -> usize {
            let doc = parse_html(body, &mut None, InternLiveId::No);
            doc.nodes
                .iter()
                .position(|n| matches!(n, HtmlNode::OpenTag { lc, .. } if *lc == tag))
                .unwrap()
        }
        fn len_of(body: &str) -> usize {
            parse_html(body, &mut None, InternLiveId::No).nodes.len()
        }
        fn doc_positions(body: &str, tag: LiveId) -> Vec<usize> {
            let doc = parse_html(body, &mut None, InternLiveId::No);
            (0..doc.nodes.len())
                .filter(|&i| matches!(&doc.nodes[i], HtmlNode::OpenTag { lc, .. } if *lc == tag))
                .collect()
        }

        let body = "<p>hello<b>x</b></p>tail";
        let (p_close, b_close) = (close_of(body, live_id!(p)), close_of(body, live_id!(b)));
        assert_eq!(ends(body), vec![
            (live_id!(p), Some(p_close), p_close + 1),
            (live_id!(b), Some(b_close), b_close + 1),
        ]);
        // `<li>` implicitly closes an open `<li>`: the first item ends where
        // the second begins, and the second at `</ul>`
        let body = "<ul><li>one<li>two</ul>";
        let ul_close = close_of(body, live_id!(ul));
        let second_li = doc_positions(body, live_id!(li))[1];
        assert_eq!(ends(body), vec![
            (live_id!(ul), Some(ul_close), ul_close + 1),
            (live_id!(li), None, second_li),
            (live_id!(li), None, ul_close),
        ]);
        // a void element is whole at its open tag, however it is written
        for body in ["<br>x", "<br/>x"] {
            let br = open_of(body, live_id!(br));
            assert_eq!(ends(body), vec![(live_id!(br), None, br + 1)], "{body:?}");
        }
        // `</br>` is a second `<br>`, not a close tag
        let brs = doc_positions("<br></br>x", live_id!(br));
        assert_eq!(ends("<br></br>x"), vec![(live_id!(br), None, brs[0] + 1), (live_id!(br), None, brs[1] + 1)]);
        let body = "<img src=x alt=y>t";
        let img = open_of(body, live_id!(img));
        assert_eq!(ends(body), vec![(live_id!(img), None, img + 3)]);
        // unclosed at end of input
        assert_eq!(ends("<b>x"), vec![(live_id!(b), None, len_of("<b>x"))]);
        // ended by an ancestor: the link ends at `</td>`
        let body = "<td><a href=u>link</td>";
        let td_close = close_of(body, live_id!(td));
        assert_eq!(ends(body), vec![
            (live_id!(td), Some(td_close), td_close + 1),
            (live_id!(a), None, td_close),
        ]);
    }

    /// The tree builder's implicit closes are applied as the element stack
    /// is built, so every consumer sees the same tree a browser would:
    /// `<li>a<li>b` is two items, `<td>a<td>b` two cells, a block start tag
    /// closes an open `<p>`, a heading closes a heading it directly follows,
    /// and a second `<a>` closes the first.
    #[test]
    fn start_tags_close_what_the_tree_builder_closes() {
        fn content(body: &str, tag: LiveId, nth: usize) -> String {
            let doc = parse_html(body, &mut None, InternLiveId::No);
            let open = (0..doc.nodes.len())
                .filter(|&i| matches!(&doc.nodes[i], HtmlNode::OpenTag { lc, .. } if *lc == tag))
                .nth(nth)
                .unwrap();
            let at = doc.new_walker_with_index(open);
            let end = at.close_index().or(at.end_index()).unwrap();
            doc.nodes[open + 1..end]
                .iter()
                .filter_map(|n| match n {
                    HtmlNode::Text { start, end, .. } => Some(&doc.decoded[*start..*end]),
                    _ => None,
                })
                .collect()
        }
        let li = live_id!(li);
        assert_eq!(content("<ul><li>one<li>two<li>three</ul>", li, 0), "one");
        assert_eq!(content("<ul><li>one<li>two<li>three</ul>", li, 1), "two");
        assert_eq!(content("<ul><li>one<li>two<li>three</ul>", li, 2), "three");
        // an item's nested list keeps its own items separate from the outer one
        assert_eq!(content("<ul><li>a<ul><li>b<li>c</ul>d<li>e</ul>", li, 0), "abcd");
        assert_eq!(content("<ul><li>a<ul><li>b<li>c</ul>d<li>e</ul>", li, 1), "b");
        let (td, tr) = (live_id!(td), live_id!(tr));
        let table = "<table><tr><td>a<td>b<tr><td>c<td>d</table>";
        assert_eq!(content(table, td, 0), "a");
        assert_eq!(content(table, td, 1), "b");
        assert_eq!(content(table, tr, 0), "ab");
        assert_eq!(content(table, tr, 1), "cd");
        assert_eq!(content("<table><tr><td>a<tbody><tr><td>b</table>", tr, 0), "a");
        let p = live_id!(p);
        assert_eq!(content("<p>one<p>two<p>three", p, 0), "one");
        assert_eq!(content("<p>text<ul><li>x</ul>after", p, 0), "text");
        assert_eq!(content("<p>text<div>block</div>", p, 0), "text");
        assert_eq!(content("<p>text<h2>head</h2>", p, 0), "text");
        assert_eq!(content("<p>a<b>bold<p>b", p, 0), "abold");
        // but not by an inline element
        assert_eq!(content("<p>text<b>bold</b>more</p>", p, 0), "textboldmore");
        assert_eq!(content("<h1>one<h2>two</h2>", live_id!(h1), 0), "one");
        assert_eq!(content("<h1><b>x<h2>two</h2></b></h1>", live_id!(h1), 0), "xtwo");
        let a = live_id!(a);
        assert_eq!(content("<a href=1>x<a href=2>y</a>", a, 0), "x");
        assert_eq!(content("<a href=1>x<a href=2>y</a>", a, 1), "y");
        assert_eq!(content("<dl><dt>t<dd>d<dt>u</dl>", live_id!(dt), 0), "t");
        assert_eq!(content("<dl><dt>t<dd>d<dt>u</dl>", live_id!(dd), 0), "d");
        // a `<td>` does not reach across its row's boundary
        assert_eq!(content("<table><tr><td><ul><li>a<li>b</ul><td>c</table>", td, 0), "ab");
        assert_eq!(content("<table><tr><td><ul><li>a<li>b</ul><td>c</table>", li, 0), "a");
    }

    /// `</br>` is read as `<br>`, so `x</br>y` breaks the line, and the
    /// newline right after `<pre>` is not content.
    #[test]
    fn br_end_tag_and_pre_newline_follow_the_tree_builder() {
        let doc = parse_html("x</br>y", &mut None, InternLiveId::No);
        let tags: Vec<_> = doc.nodes.iter().filter_map(|n| match n {
            HtmlNode::OpenTag { lc, .. } => Some(("open", *lc)),
            HtmlNode::CloseTag { lc, .. } => Some(("close", *lc)),
            _ => None,
        }).collect();
        assert_eq!(tags, vec![("open", live_id!(br))]);
        assert_eq!(text_of("<pre>\nx</pre>"), "x");
        assert_eq!(text_of("<pre>\n\nx</pre>"), "\nx");
        assert_eq!(text_of("<pre>\r\nx</pre>"), "x");
        assert_eq!(text_of("<pre>x\n</pre>"), "x\n");
        assert_eq!(text_of("<pre class=c>\nx</pre>"), "x");
        // only pre-like elements do this
        assert_eq!(text_of("<p>\nx</p>"), " x");
    }

    /// NUL is dropped from text and replaced in attribute values.
    #[test]
    fn nul_is_dropped_from_text_and_replaced_in_values() {
        assert_eq!(text_of("a\0b"), "ab");
        let doc = parse_html("<a b=\"x\0y\">t</a>", &mut None, InternLiveId::No);
        let mut w = doc.new_walker();
        while !w.done() && w.open_tag_lc().is_none() {
            w.walk();
        }
        assert_eq!(w.find_attr_lc(live_id!(b)), Some("x\u{fffd}y"));
        assert_nodes_consistent("a\0b<c\0 d=\0>\0</c>");
    }

    /// `<pre>` is tracked on the same stack as every other element, so an
    /// enclosing close tag that ends it also ends its whitespace preservation.
    #[test]
    fn pre_ended_by_an_ancestor_stops_preserving_whitespace() {
        assert_eq!(text_of("<div><pre>a  b</div>c  d"), "a  bc d");
        assert_eq!(text_of("<p><code>x</p>  y  z"), "x y z");
        assert_eq!(text_of("<blockquote><pre>a  b</blockquote>c  d"), "a  bc d");
    }

    /// `<!>` and `<!->` are complete (empty) bogus comments, and a comment is
    /// not content, so the text run continues across it with one space.
    #[test]
    fn empty_declarations_and_comments_do_not_split_the_text() {
        assert_eq!(text_of("a<!>b"), "ab");
        assert_eq!(text_of("a<!->b"), "ab");
        assert_eq!(text_of("a<!>b>c"), "ab>c");
        assert_eq!(text_of("a <!-- c --> b"), "a b");
        assert_eq!(text_of("a </> b"), "a b");
        assert_eq!(text_of("a <!DOCTYPE x> b"), "a b");
        assert_eq!(text_of("<p> a <!-- c --> </p>"), " a ");
        assert_nodes_consistent("a <!-- c --> b");
        assert_nodes_consistent("<p> <!-- c --> </p>");
    }

    /// The input stream turns `\r\n` and a lone `\r` into `\n`.
    #[test]
    fn carriage_returns_are_normalized() {
        assert_eq!(text_of("<pre>a\r\nb\rc</pre>"), "a\nb\nc");
        let doc = parse_html("<a title=\"x\r\ny\">t</a>", &mut None, InternLiveId::No);
        let mut w = doc.new_walker();
        while !w.done() && w.open_tag_lc().is_none() {
            w.walk();
        }
        assert_eq!(w.find_attr_lc(live_id!(title)), Some("x\ny"));
        assert_eq!(text_of("a\r\nb"), "a b");
    }

    /// The tokenizer drops every attribute after the first with the same
    /// name, so a consumer iterating attributes sees one `data-mx-color`.
    #[test]
    fn duplicate_attributes_are_dropped() {
        let doc = parse_html("<a HREF=x Href=y b=1 b=2 c c>t</a>", &mut None, InternLiveId::No);
        let attrs: Vec<_> = doc.nodes.iter().filter_map(|n| match n {
            HtmlNode::Attribute { lc, start, end, .. } => Some((*lc, doc.decoded[*start..*end].to_string())),
            _ => None,
        }).collect();
        assert_eq!(attrs, vec![
            (live_id!(href), "x".into()), (live_id!(b), "1".into()), (live_id!(c), String::new()),
        ]);
    }

    /// An end tag followed by junk and then end of input is dropped like any
    /// other tag cut off by end of input.
    #[test]
    fn an_end_tag_cut_off_by_end_of_input_is_dropped() {
        for body in ["<b>x</b/junk", "<a>t</a x", "<b>x</b "] {
            let doc = parse_html(body, &mut None, InternLiveId::No);
            assert!(!doc.nodes.iter().any(|n| matches!(n, HtmlNode::CloseTag { .. })), "{body:?}");
        }
        assert_eq!(text_of("<b>x</b/junk"), "x");
    }

    /// `find_tag_text` answers for the first matching element only.
    #[test]
    fn find_tag_text_does_not_fall_through_to_a_later_element() {
        let doc = parse_html("<p><b>x</b>y</p><p>z</p>", &mut None, InternLiveId::No);
        assert_eq!(doc.new_walker().find_tag_text(live_id!(p)), Some("x"));
        let doc = parse_html("<p></p><p>z</p>", &mut None, InternLiveId::No);
        assert_eq!(doc.new_walker().find_tag_text(live_id!(p)), None);
    }

    #[test]
    fn all_ws_matches_the_decoded_text() {
        for body in [
            " &#11;",
            "&nbsp;",
            "&nbsp;&nbsp;",
            " &nbsp;",
            "&#32;",
            "&#32;x",
            "<td>&nbsp;</td>",
            "<td>&nbsp;&nbsp;</td>",
        ] {
            assert_nodes_consistent(body);
        }
    }

    /// Malformed input must still produce a walkable document rather than a
    /// panic or a corrupted node range.
    #[test]
    fn malformed_input_stays_walkable() {
        for body in [
            "", "<", ">", "</", "/>", "<>", "</>", "<//>", "< />", "<a", "<a ",
            "<a href", "<a href=", "<a href='", "<a href=\"", "<!--", "<!---",
            "<!-->", "<!--->", "<!", "<!DOCTYPE html>", "<?xml version='1'?>",
            "<?", "<a?b>", "&", "&#", "&#x", "&amp", "<p>&", "</p></p></p>",
            "<b><i></b></i>", "<a href=x/ y=2>t</a>", "<a//b>", "\u{feff}<p>x</p>",
            "<é>text</é>", "<p>🙂<br>👨‍👩‍👧</p>", "<p>\r\n\tx</p>",
        ] {
            assert_nodes_consistent(body);
            // walking the whole document must not panic
            let doc = parse_html(body, &mut None, InternLiveId::No);
            let mut walker = doc.new_walker();
            while !walker.done() {
                let _ = walker.text();
                let _ = walker.open_tag();
                let _ = walker.close_tag();
                let _ = walker.find_attr_lc(live_id!(href));
                let _ = walker.find_text();
                let _ = walker.text_is_all_ws();
                let before = walker.index();
                let mut probe = doc.new_walker_with_index(before);
                probe.jump_to_close();
                assert!(probe.index() >= before, "{body:?}: jump_to_close moved backwards");
                walker.walk();
            }
        }
    }

    /// Interning changes how names are stored, never the shape of the document.
    #[test]
    fn interning_does_not_change_the_document() {
        for body in ["<p class='a'>x</p>", "<a href=y>&amp;</a>", "<pre>a  b</pre>"] {
            let plain = parse_html(body, &mut None, InternLiveId::No);
            let interned = parse_html(body, &mut None, InternLiveId::Yes);
            assert_eq!(plain.decoded, interned.decoded, "{body:?}");
            assert_eq!(plain.nodes.len(), interned.nodes.len(), "{body:?}");
        }
    }
}
