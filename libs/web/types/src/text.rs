use std::sync::{Arc, OnceLock};

/// A `font-family` list, shared by reference: a computed style and every
/// `FontSpec` built from it point at one allocation.
pub type FontFamilies = Arc<[Arc<str>]>;

#[derive(Clone, Debug, PartialEq)]
pub struct FontSpec {
    /// The `font-family` list, shared with the computed style it came from.
    pub families: FontFamilies,
    pub size_px: f32,
    /// CSS font-weight: 100..=900 (400 = normal, 700 = bold).
    pub weight: u16,
    pub italic: bool,
    /// `letter-spacing` in px: added after every cluster of the text.
    pub letter_spacing: f32,
    /// `word-spacing` in px: added after every space.
    pub word_spacing: f32,
}

impl FontSpec {
    /// The initial `font-family` list, `sans-serif`: one allocation per process.
    pub fn default_families() -> FontFamilies {
        static INITIAL: OnceLock<FontFamilies> = OnceLock::new();
        INITIAL.get_or_init(|| Self::families_from_strs(&["sans-serif"])).clone()
    }

    /// A family list holding `names` in order.
    pub fn families_from_strs(names: &[&str]) -> FontFamilies {
        names.iter().map(|&name| Arc::from(name)).collect()
    }

    /// The default font with `families` in place of the initial list.
    pub fn from_families(families: FontFamilies) -> Self {
        Self { families, ..Self::default() }
    }

    /// The default font with the family list `names`.
    pub fn with_families(names: &[&str]) -> Self {
        Self::from_families(Self::families_from_strs(names))
    }

    /// The family names in order.
    pub fn family_names(&self) -> impl Iterator<Item = &str> + '_ {
        self.families.iter().map(|name| &**name)
    }

    pub fn is_spaced(&self) -> bool {
        self.letter_spacing != 0.0 || self.word_spacing != 0.0
    }

    /// What `letter-spacing` and `word-spacing` add after one cluster: nothing after a
    /// character without an advance, the word spacing too after a space (CSS Text 3 §8).
    pub fn cluster_spacing(&self, cluster: &str) -> f32 {
        match cluster.chars().next() {
            None => 0.0,
            Some(c) if c == '\u{200B}' || c.is_control() => 0.0,
            Some(' ' | '\u{A0}') => self.letter_spacing + self.word_spacing,
            Some(_) => self.letter_spacing,
        }
    }

    /// The advance the two spacing properties add to `text`; every measurer adds it.
    pub fn spacing(&self, text: &str) -> f32 {
        if !self.is_spaced() {
            return 0.0;
        }
        spacing_clusters(text).map(|c| self.cluster_spacing(c)).sum()
    }
}

/// True for a character that stays with the one before it: combining marks, variation
/// selectors, emoji modifiers and the zero width joiner.
fn extends_cluster(c: char) -> bool {
    matches!(c as u32, 0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE00..=0xFE0F
        | 0xFE20..=0xFE2F | 0x200D | 0x1F3FB..=0x1F3FF | 0xE0100..=0xE01EF)
}

/// The units `letter-spacing` separates: a character with the marks that extend it, and the
/// characters a zero width joiner ties together. Measuring and drawing share this split.
pub fn spacing_clusters(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        let mut chars = rest.char_indices();
        let (_, mut prev) = chars.next()?;
        let end = chars.find(|&(_, c)| {
            let joined = extends_cluster(c) || prev == '\u{200D}';
            prev = c;
            !joined
        }).map_or(rest.len(), |(i, _)| i);
        let (cluster, tail) = rest.split_at(end);
        rest = tail;
        Some(cluster)
    })
}

impl Default for FontSpec {
    fn default() -> Self {
        Self {
            families: Self::default_families(),
            size_px: 16.0,
            weight: 400,
            italic: false,
            letter_spacing: 0.0,
            word_spacing: 0.0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FontMetrics {
    pub ascent: f32,
    pub descent: f32,
    pub line_height: f32,
}

/// Decouples headless layout (`makepad-web-layout`) from GPU text shaping (`draw/src/text`).
pub trait TextMeasurer {
    fn font_metrics(&mut self, font: &FontSpec) -> FontMetrics;
    fn measure_width(&mut self, font: &FontSpec, text: &str) -> f32;
}

/// Deterministic monospace measurer (`0.6 * font.size_px` per char) for headless layout tests.
#[derive(Clone, Copy, Debug, Default)]
pub struct FixedTextMeasurer;

impl TextMeasurer for FixedTextMeasurer {
    fn font_metrics(&mut self, font: &FontSpec) -> FontMetrics {
        let size = font.size_px.max(1.0);
        FontMetrics {
            ascent: size * 0.8,
            descent: size * 0.2,
            line_height: size * 1.2,
        }
    }

    fn measure_width(&mut self, font: &FontSpec, text: &str) -> f32 {
        let advance = font.size_px.max(1.0) * 0.6;
        text.chars().count() as f32 * advance + font.spacing(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_text_measurer_is_deterministic() {
        let mut m = FixedTextMeasurer;
        let font = FontSpec { size_px: 20.0, ..FontSpec::default() };
        let metrics = m.font_metrics(&font);
        assert!((metrics.ascent - 16.0).abs() < 1e-4);
        assert!((metrics.descent - 4.0).abs() < 1e-4);
        assert!((metrics.line_height - 24.0).abs() < 1e-4);
        assert!((m.measure_width(&font, "hello") - 60.0).abs() < 1e-4);
    }

    #[test]
    fn spacing_adds_per_cluster_and_per_space() {
        let font = FontSpec { size_px: 10.0, letter_spacing: 2.0, word_spacing: 3.0, ..FontSpec::default() };
        assert_eq!(FixedTextMeasurer.measure_width(&font, "a b"), 27.0, "three advances, three letter gaps, one word gap");
        assert_eq!(font.spacing("a\u{A0}b"), 9.0, "a no-break space is a word separator");
        assert_eq!(font.spacing("e\u{301}a\u{200B}"), 4.0, "a mark stays with its base; a zero width space adds nothing");
        let clusters: Vec<&str> = spacing_clusters("e\u{301}x\u{1F469}\u{200D}\u{1F4BB}\u{1F44D}\u{1F3FD}").collect();
        assert_eq!(clusters, ["e\u{301}", "x", "\u{1F469}\u{200D}\u{1F4BB}", "\u{1F44D}\u{1F3FD}"]);
        assert_eq!(spacing_clusters("").count(), 0);
        let negative = FontSpec { letter_spacing: -1.0, ..font.clone() };
        assert_eq!(negative.spacing("ab"), -2.0);
        let plain = FontSpec { size_px: 10.0, ..FontSpec::default() };
        assert!(!plain.is_spaced() && plain.spacing("a b") == 0.0);
    }

    #[test]
    fn default_families_share_one_allocation() {
        let (a, b) = (FontSpec::default(), FontSpec::default());
        assert!(Arc::ptr_eq(&a.families, &b.families), "the initial list is shared");
        assert_eq!(a.family_names().collect::<Vec<_>>(), ["sans-serif"]);
        let named = FontSpec::with_families(&["Ahem", "serif"]);
        assert_eq!(named.family_names().collect::<Vec<_>>(), ["Ahem", "serif"]);
        assert!(Arc::ptr_eq(&named.clone().families, &named.families), "a clone shares the list");
    }
}
