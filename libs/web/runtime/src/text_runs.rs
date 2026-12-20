//! Where the characters of laid-out text stand. Layout leaves runs in visual order with no
//! word of the source they came from; here each is traced back to its place in the text, so
//! ranges, carets and canvas metrics agree on the edges of every character.
#![forbid(unsafe_code)]
use crate::js_host::WebHost;
use makepad_web_css::Direction;
use makepad_web_layout::{LayoutNodeId, LineItem, PaintableTree, TextFragment};
use makepad_web_types::{spacing_clusters, FontSpec, Rect};

/// The advances of texts in a font.
pub(crate) type Measure<'a> = dyn FnMut(&FontSpec, &[String]) -> Vec<f32> + 'a;

/// A run of text in one direction on one line.
pub(crate) struct TextRun {
    /// The box whose line holds the run, and its place there, unmapped.
    pub index: usize,
    /// Its line there and its item in that.
    pub place: (usize, usize),
    pub rect: Rect,
    pub font: FontSpec,
    pub rtl: bool,
    /// What is shown, in reading order.
    pub text: String,
    /// Where each grapheme cluster starts, in bytes of `text` and UTF-16 units of the source,
    /// and after them where the last one ends.
    pub cuts: Vec<(usize, usize)>,
}

impl TextRun {
    /// A run that shows `text` as it is, from UTF-16 unit `start` of its source.
    pub fn plain(index: usize, rect: Rect, font: FontSpec, text: String, start: usize) -> Self {
        let mut units = start;
        let mut cuts = Vec::new();
        let mut byte = 0;
        for cluster in graphemes(&text) {
            cuts.push((byte, units));
            byte += cluster.len();
            units += cluster.encode_utf16().count();
        }
        cuts.push((byte, units));
        Self { index, place: (0, 0), rect, font, rtl: false, text, cuts }
    }
    /// An ellipsis that stands for its source up to unit `end`, when there is any.
    fn up_to(mut self, end: usize) -> Option<Self> {
        self.cuts[1].1 = end;
        (self.start() < end).then_some(self)
    }
    pub fn start(&self) -> usize { self.cuts[0].1 }
    pub fn end(&self) -> usize { self.cuts[self.cuts.len() - 1].1 }
    pub fn clusters(&self) -> usize { self.cuts.len() - 1 }
    /// What clusters `from..to` show, in reading order.
    pub fn shown(&self, from: usize, to: usize) -> &str { &self.text[self.cuts[from].0..self.cuts[to].0] }
    /// What clusters `from..to` show as it is handed to the rasterizer: left to right, but
    /// for the cursive scripts, which it shapes from reading order.
    pub fn drawn(&self, from: usize, to: usize) -> String {
        let text = self.shown(from, to);
        if !self.rtl || text.chars().any(cursive) { return text.to_owned(); }
        (from..to).rev().map(|k| self.shown(k, k + 1)).collect()
    }
    /// The last cluster boundary not after unit `at` of the source, the first of several there.
    fn cut_before(&self, at: usize) -> usize {
        let last = self.cuts.partition_point(|c| c.1 <= at).saturating_sub(1);
        self.cuts.partition_point(|c| c.1 < self.cuts[last].1)
    }
    /// The first cluster boundary not before unit `at` of the source.
    fn cut_after(&self, at: usize) -> usize { self.cuts.partition_point(|c| c.1 < at).min(self.clusters()) }
    /// The clusters that show any of units `start..end` of the source.
    pub fn cover(&self, start: usize, end: usize) -> Option<(usize, usize)> {
        (start < end && self.start() < end && start < self.end()).then(|| (self.cut_before(start), self.cut_after(end)))
    }
    /// Where cluster boundaries `at` stand, from the left edge of the run.
    pub fn edges(&self, at: &[usize], measure: &mut Measure) -> Vec<f32> { self.edges_in(self.rect.width, at, measure) }
    /// [`Self::edges`] of a run that is `length` long along its line.
    pub fn edges_in(&self, length: f32, at: &[usize], measure: &mut Measure) -> Vec<f32> {
        let mut texts: Vec<String> = at.iter().map(|&k| self.shown(0, k).to_owned()).collect();
        texts.push(self.text.clone());
        let widths = measure(&self.font, &texts);
        // The letter-spacing after the last cluster may be no part of the run.
        let spaced = widths[at.len()];
        let total = if (spaced - self.font.letter_spacing - length).abs() < (spaced - length).abs() { spaced - self.font.letter_spacing } else { spaced };
        let scale = if total <= 0.0 { 0.0 } else if (total - length).abs() < 0.01 { 1.0 } else { length / total };
        widths[..at.len()].iter().zip(at).map(|(&w, &k)| {
            let along = if k == self.clusters() { length } else { w * scale };
            if self.rtl { length - along } else { along }
        }).collect()
    }
    /// The unit of the source whose edge is nearest to `x`, from the left edge of the run. A
    /// point halfway across a character belongs to its start.
    pub fn nearest(&self, x: f32, measure: &mut Measure) -> usize {
        let along = |edge: f32| if self.rtl { self.rect.width - edge } else { edge };
        let x = along(x);
        // The last boundary not after the point, between which and the next one it lies.
        let (mut low, mut high) = (0, self.clusters());
        while high - low > 1 {
            let mid = (low + high) / 2;
            if along(self.edges(&[mid], measure)[0]) <= x { low = mid } else { high = mid }
        }
        let edges = self.edges(&[low, high], measure);
        let middle = (along(edges[0]) + along(edges[1])) / 2.0;
        self.cuts[if x > middle { high } else { low }].1
    }
}

/// The boxes of units `start..end` of the source, one for each run they touch, with the box
/// each lies in; when the two are equal, the caret there, of no width.
pub(crate) fn selection(runs: &[TextRun], start: usize, end: usize, measure: &mut Measure) -> Vec<(usize, Rect)> {
    if start >= end {
        return caret(runs, end).map(|(run, k)| {
            let x = run.rect.x + run.edges(&[k], measure)[0];
            (run.index, Rect::new(x, run.rect.y, 0.0, run.rect.height))
        }).into_iter().collect();
    }
    runs.iter().filter_map(|run| {
        let (from, to) = run.cover(start, end)?;
        let edges = run.edges(&[from, to], measure);
        let left = edges[0].min(edges[1]);
        Some((run.index, Rect::new(run.rect.x + left, run.rect.y, (edges[0] - edges[1]).abs(), run.rect.height)))
    }).collect()
}

/// The run and the cluster boundary a caret at unit `at` stands at: before the character
/// there, or after the last.
pub(crate) fn caret(runs: &[TextRun], at: usize) -> Option<(&TextRun, usize)> {
    let inside = runs.iter().find(|r| r.start() <= at && at < r.end());
    let run = inside.or_else(|| runs.iter().find(|r| r.end() == at))
        .or_else(|| runs.iter().filter(|r| r.start() > at).min_by_key(|r| r.start()))
        .or_else(|| runs.iter().max_by_key(|r| r.end()))?;
    Some((run, if at <= run.start() { 0 } else { run.cut_before(at) }))
}

/// The runs `tree` shows `source` in, the text of the boxes `shows` names, in the order those
/// have; `None` when what is shown is not the text, as under `-webkit-text-security`, or not
/// all of it.
pub(crate) fn of_text(tree: &PaintableTree, shows: impl Fn(LayoutNodeId) -> bool, source: &str) -> Option<Vec<TextRun>> {
    let shows = &shows;
    let lines = tree.nodes.iter().enumerate().flat_map(|(index, block)| block.lines.iter().enumerate().map(move |(line, l)| {
        ((index, line), l.items.iter().enumerate().filter_map(|(i, item)| match item {
            LineItem::Text(t) if t.node.is_some_and(shows) => Some((i, t)),
            _ => None,
        }).collect())
    }));
    on_lines(tree, lines, source).filter(|(_, clipped)| !clipped).map(|(runs, _)| runs)
}

/// The fragments of one source on a line of a box, with their items there.
pub(crate) type OnLine<'t> = ((usize, usize), Vec<(usize, &'t TextFragment)>);

/// [`of_text`] for a source whose fragments are known, line by line, and whether an ellipsis ends
/// any of them. That is a run of one cluster, which stands for the text cut after its line.
pub(crate) fn on_lines<'t>(tree: &PaintableTree, lines: impl Iterator<Item = OnLine<'t>>, source: &str) -> Option<(Vec<TextRun>, bool)> {
    let mut runs: Vec<TextRun> = Vec::new();
    // Whether an ellipsis was met, and whether no run came after it.
    let (mut clipped, mut skips) = (false, false);
    // That ellipsis, up to where the source goes on.
    let mut cut: Option<TextRun> = None;
    let mut cursor = Cursor { source, byte: 0, units: 0 };
    for ((index, line), shown) in lines {
        if shown.is_empty() { continue; }
        let rtl = tree.nodes[shown[0].1.owner].style.inherited.direction == Direction::Rtl;
        let mut placed: Vec<Option<TextRun>> = shown.iter().map(|_| None).collect();
        let mut open: Vec<usize> = (0..shown.len()).collect();
        let mut ellipsis = false;
        while !open.is_empty() {
            // The run that goes on where the last one stopped. Of several the one that
            // skips least and reaches furthest, then the first in the line's direction.
            let next = open.iter().filter_map(|&i| Some((i, cursor.follow(&shown[i].1.text, rtl, skips)?)))
                .min_by_key(|(i, f)| (f.places[0], usize::MAX - f.places.len(), if rtl { shown.len() - i } else { *i }));
            let Some((i, found)) = next else {
                // The ellipsis of a line is its last item.
                let last = shown.len() - 1;
                if open.last() != Some(&last) || (last == 0 && shown[0].1.text != "…") { return None; }
                open.pop();
                (ellipsis, clipped, skips) = (true, true, true);
                continue;
            };
            skips = false;
            open.retain(|&o| o != i);
            let (item, t) = shown[i];
            let cuts = cursor.cuts(&found);
            runs.extend(cut.take().and_then(|cut| cut.up_to(cuts[0].1)));
            placed[i] = Some(TextRun {
                index, place: (line, item), rect: t.rect, font: tree.fragment_font(t).clone(), rtl: found.rtl, text: found.text, cuts,
            });
        }
        runs.extend(placed.into_iter().flatten());
        if ellipsis {
            let (item, t) = shown[shown.len() - 1];
            cut = Some(TextRun {
                index, place: (line, item), rect: t.rect, font: tree.fragment_font(t).clone(), rtl: false, text: t.text.clone(),
                cuts: vec![(0, cursor.units), (t.text.len(), cursor.units)],
            });
        }
    }
    runs.extend(cut.and_then(|cut| cut.up_to(cursor.units + source[cursor.byte..].encode_utf16().count())));
    Some((runs, clipped))
}

/// How far the runs found so far reach into the source.
struct Cursor<'a> { source: &'a str, byte: usize, units: usize }

struct Found {
    rtl: bool,
    /// In reading order.
    text: String,
    /// The byte of the source each character comes from, then the byte after the last.
    places: Vec<usize>,
}

impl Cursor<'_> {
    /// Where the source goes on as `shown` does, in the direction its characters have or,
    /// under an override, in the other; from here on, or with `skips` from further on.
    fn follow(&self, shown: &str, paragraph_rtl: bool, skips: bool) -> Option<Found> {
        let likely = if shown.chars().any(strong_rtl) { true }
            else if shown.chars().any(char::is_alphanumeric) { false } else { paragraph_rtl };
        [likely, !likely].into_iter().find_map(|rtl| {
            let text = if rtl { let mut all: Vec<_> = graphemes(shown).collect(); all.reverse(); all.concat() } else { shown.to_owned() };
            let mut later = self.source[self.byte..].char_indices().skip(1).filter(|_| skips);
            let places = self.places(self.byte, &text, rtl).or_else(|| later.find_map(|(i, _)| self.places(self.byte + i, &text, rtl)))?;
            Some(Found { rtl, text, places })
        })
    }
    /// [`Found::places`] of `text`, which the source shows from byte `from` on.
    fn places(&self, from: usize, text: &str, rtl: bool) -> Option<Vec<usize>> {
        let mut source = self.source[from..].char_indices().map(|(i, c)| (from + i, c));
        let mut places = Vec::with_capacity(text.len() + 1);
        let mut wanted = text.chars();
        let mut end = from;
        while let Some(want) = wanted.next() {
            loop {
                let (here, c) = source.next()?;
                end = here + c.len_utf8();
                if same(c, want, rtl) { places.push(here); break; }
                // One letter may become several, as ß becomes SS.
                let mut upper = c.to_uppercase();
                if upper.len() > 1 && upper.next().is_some_and(|u| same(u, want, rtl)) {
                    places.push(here);
                    for u in upper {
                        if !same(u, wanted.next()?, rtl) { return None; }
                        places.push(here);
                    }
                    break;
                }
                if !unshown(c) && !accent(c) { return None; }
            }
        }
        places.push(end);
        Some(places)
    }
    /// The cluster boundaries of a run found here, which moves on past it.
    fn cuts(&mut self, found: &Found) -> Vec<(usize, usize)> {
        let (mut byte, mut scalar) = (0, 0);
        let mut cuts = Vec::new();
        let mut to = |place: usize| {
            self.units += self.source[self.byte..place].encode_utf16().count();
            self.byte = place;
            self.units
        };
        for cluster in graphemes(&found.text) {
            cuts.push((byte, to(found.places[scalar])));
            byte += cluster.len();
            scalar += cluster.chars().count();
        }
        cuts.push((byte, to(found.places[scalar])));
        cuts
    }
}

/// Whether the source character `c` may be shown as `want`: white space collapses,
/// `text-transform` changes case and takes the accents of Greek letters, a soft hyphen shows at
/// a break, and a right-to-left run mirrors its punctuation.
fn same(c: char, want: char, mirrored: bool) -> bool {
    let sign = |c: char| !c.is_alphanumeric() && !c.is_whitespace() && !unshown(c);
    let greek = |c: char| c.is_alphabetic() && matches!(c, '\u{370}'..='\u{3FF}' | '\u{1F00}'..='\u{1FFF}');
    c == want || (c.is_whitespace() && want.is_whitespace()) || (greek(c) && greek(want)) || (mirrored && sign(c) && sign(want) && c.is_ascii() == want.is_ascii())
        || (c.is_alphabetic() && c.to_lowercase().eq(want.to_lowercase())) || (c == '\u{AD}' && matches!(want, '\u{2010}' | '-'))
}

/// Characters layout may leave out: collapsed white space, controls and soft hyphens.
fn unshown(c: char) -> bool {
    c.is_whitespace() || c.is_control() || bidi_control(c) || matches!(c, '\u{AD}' | '\u{200B}' | '\u{FEFF}')
}

/// The marks a letter may lose in another case.
fn accent(c: char) -> bool { matches!(c, '\u{300}'..='\u{36F}') }

fn bidi_control(c: char) -> bool {
    matches!(c, '\u{61C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

fn strong_rtl(c: char) -> bool {
    matches!(c as u32, 0x0590..=0x065F | 0x066E..=0x06EF | 0x06FA..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFC
        | 0x10800..=0x10FFF | 0x1E800..=0x1EFFF)
}

fn cursive(c: char) -> bool {
    matches!(c as u32, 0x0600..=0x08FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFC)
}

/// Whether laying out `text` may put its characters in another order.
pub(crate) fn reorders(text: &str) -> bool { text.chars().any(|c| strong_rtl(c) || bidi_control(c)) }

/// The extended grapheme clusters of `text` (UAX #29).
pub(crate) fn graphemes(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        let first = spacing_clusters(rest).next()?;
        // `letter-spacing` goes by the joiner alone; only pictographs and conjuncts pass it here.
        let mut end = first.match_indices('\u{200D}').map(|(i, j)| i + j.len())
            .find(|&i| first[i..].chars().next().is_some_and(|c| c.is_alphanumeric() && !indic(c)))
            .unwrap_or(first.len());
        let mut flags = 0;
        while let Some(c) = rest[end..].chars().next() {
            let last = rest[..end].chars().next_back().unwrap_or(c);
            if flag(last) && flag(c) { flags += 1; }
            let joined = (flag(last) && flag(c) && flags % 2 == 1) || hangul(last, c) || vowel_sign(c) || (last == '\r' && c == '\n');
            if !joined { break; }
            end += spacing_clusters(&rest[end..]).next().map_or(c.len_utf8(), str::len);
        }
        let (cluster, tail) = rest.split_at(end);
        rest = tail;
        Some(cluster)
    })
}

fn flag(c: char) -> bool { matches!(c, '\u{1F1E6}'..='\u{1F1FF}') }
fn indic(c: char) -> bool { matches!(c, '\u{900}'..='\u{DFF}') }

/// Whether two Hangul jamo or syllables form one syllable (GB6 to GB8).
fn hangul(a: char, b: char) -> bool {
    let kind = |c: char| match c as u32 {
        0x1100..=0x115F | 0xA960..=0xA97C => Some((true, false, false)),
        0x1160..=0x11A7 | 0xD7B0..=0xD7C6 => Some((false, true, false)),
        0x11A8..=0x11FF | 0xD7CB..=0xD7FB => Some((false, false, true)),
        u @ 0xAC00..=0xD7A3 => Some((true, true, (u - 0xAC00) % 28 != 0)),
        _ => None,
    };
    // Whether each has a leading consonant, a vowel and a trailing consonant.
    let (Some((lead, vowel, trail)), Some((next_lead, next_vowel, next_trail))) = (kind(a), kind(b)) else { return false };
    if trail { !next_lead && !next_vowel && next_trail } else if vowel { !next_lead } else { lead && !next_trail || next_vowel }
}

/// The vowel signs, viramas and tone marks of the Indic and South-East Asian scripts.
fn vowel_sign(c: char) -> bool {
    let u = c as u32;
    if (0x0900..=0x0DFF).contains(&u) {
        // The blocks share one plan: signs first and last, letters between.
        return matches!(u & 0x7F, 0x00..=0x03 | 0x3C | 0x3E..=0x4D | 0x55..=0x57 | 0x62..=0x63) && !(u == 0x0950 || u == 0x0B83);
    }
    matches!(u, 0x0E31 | 0x0E33..=0x0E3A | 0x0E47..=0x0E4E | 0x0EB1 | 0x0EB3..=0x0EBC | 0x0EC8..=0x0ECD
        | 0x0F71..=0x0F84 | 0x0F8D..=0x0FBC | 0x102B..=0x103E | 0x17B4..=0x17D3)
}

impl WebHost {
    /// The boxes of units `start..end` of the text node `node` as it is laid out, unmapped;
    /// `None` when it shows something else than its text.
    pub(crate) fn text_selection(&mut self, node: makepad_web_dom::NodeId, start: usize, end: usize) -> Option<Vec<(usize, Rect)>> {
        let source = self.page.dom.character_data(node)?;
        let runs = of_text(&self.paint_tree, |id| id == crate::tree_build::layout_id(node), source)?;
        Some(selection(&runs, start, end, &mut |font, texts| self.measure_widths(font, texts)))
    }
}
