//! The last link of every font chain: the operating system's own fonts.
//!
//! A character no member of a family covers (Devanagari, Arabic, Thai, Hangul
//! in a UI themed with a Latin face) is looked up once, by script, among the
//! installed fonts the OS itself draws that script with
//! ([`makepad_font_core::system_fonts`]). The face found joins every family
//! after its own faces ([`super::loader::Loader::add_system_fallback`]), memory-mapped, and
//! the text lays out again with real glyphs. Nothing is read before such a
//! miss, each character is looked up at most once per weight, and the lookup,
//! the mapping and the parse run on the task pool, one lookup per weight at a
//! time (what other texts miss meanwhile goes next, as one): the text draws
//! without the face until the answer lands. Under a `System` font set a
//! bundled CJK or emoji face waits for that answer and takes only what the OS
//! has no face for. Where the OS lists its fonts in an index (Linux, Windows,
//! Android), that index is built on the pool too ([`SystemFallback::start_prewarm`]).
//!
//! Under a `System` font set a cluster of emoji presentation (`❌`, a keycap) is
//! asked for whole, once per weight, before it is shaped, for a colour face: its
//! selector or keycap mark picks the OS's emoji face, even where a text face has
//! a plain glyph for it. Where the OS has no colour face for it, one that draws
//! it plain joins too, behind the bundled colour face. What the OS had no face
//! for before its index held every installed face (Windows and Android answer
//! from their own tables meanwhile) is asked for again once it does.

use {
    super::{
        font::{colour_face_draws_glyph, draws_emoji_in_colour, has_color_bitmaps, Font, FontId},
        font_face::{FontFace, ParsedFontFace},
        font_family::{FontDiagnostics, FontFamily, FontFamilyId},
        layouter::{LaidoutText, Layouter},
        loader::FontDefinition,
        shaper::{mark_missing_glyph_for_warning, missing_glyph_message, WARNED_MISSING_GLYPHS},
    },
    crate::makepad_platform::{
        font_policy::needs_emoji_presentation,
        log,
        thread::{Class, TaskHandle, TaskPool},
        HostBuf,
    },
    fxhash::{FxHashMap, FxHashSet},
    makepad_font_core::system_fonts::{self, fallback_script, Script, SystemFont},
    std::{
        borrow::Cow,
        hash::{Hash, Hasher},
        rc::Rc,
    },
    unicode_segmentation::UnicodeSegmentation,
};

/// Whether a miss of `ch` is reported by the OS font lookup
/// ([`SystemFallback::request`], once, after the OS fonts were asked) rather
/// than by the shaper or layouter, which see it a moment before.
pub(crate) fn reports_miss(ch: char) -> bool {
    !needs_no_glyph(ch)
}

/// Characters a font chain never draws a glyph for: no lookup.
fn needs_no_glyph(ch: char) -> bool {
    ch.is_ascii()
        || ch.is_whitespace()
        || ch.is_control()
        || matches!(ch,
            '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{115F}'..='\u{1160}' | '\u{17B4}'..='\u{17B5}'
            | '\u{180B}'..='\u{180F}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}' | '\u{3164}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}'
            | '\u{FFA0}' | '\u{FFF0}'..='\u{FFF8}' | '\u{E0000}'..='\u{E0FFF}')
}

/// Where the OS lookup of a character, or of an emoji cluster, at one weight, stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Lookup {
    /// Waiting for the task pool or on it: a bundled face waits for its answer.
    Pending,
    /// A face the OS found covers it.
    Resolved,
    /// The OS has no face for it: under a `System` font set the bundled faces are next.
    Exhausted,
}

/// How a character is asked for: as text, or in a cluster of emoji presentation under a
/// `System` font set, for a colour face (a text face with a plain glyph for it does not do).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Presentation {
    Text,
    Emoji,
}

/// Characters families missed, with who missed them (for the warnings): the characters of a
/// text, or one cluster of emoji presentation.
type Misses = Vec<(FontDiagnostics, Presentation, String)>;

/// A face the worker found, mapped and parsed.
struct Found {
    id: FontId,
    script: Script,
    presentation: Presentation,
    font: SystemFont,
    face: ParsedFontFace,
    has_wght: bool,
}

/// A lookup's answer: the faces found, in order, and what none of them draws ([`lookup_units`]:
/// a character, or an emoji cluster whole, in colour).
struct Answer {
    found: Vec<Found>,
    uncovered: FxHashSet<(String, Presentation)>,
    /// The OS answered from every installed face ([`system_fonts::full_index_ready`]): only
    /// then is a character none of them draws exhausted.
    index_complete: bool,
}

/// One weight's lookups: one on the task pool at a time, what is missed meanwhile goes next.
#[derive(Default)]
struct WeightLookups {
    running: Option<(TaskHandle<Answer>, Misses)>,
    queued: Misses,
    /// What the OS had no face for before its index was complete: asked for again once it is.
    after_index: Misses,
}

/// The background build of the installed-font index ([`system_fonts::prewarm`]).
enum Prewarm {
    NotStarted,
    Running(TaskHandle<()>),
    /// Built, or never built here: the platform needs no index, or has no task pool.
    Done,
}

pub(crate) struct SystemFallback {
    /// Each (character, heavy) looked up as text, and where its lookup stands.
    lookups: FxHashMap<(char, bool), Lookup>,
    /// Each cluster of emoji presentation looked up whole, regular then heavy, and where its
    /// lookup stands: two keycaps of one mark (`#⃣`, `#️⃣`) may take different faces.
    emoji_lookups: [FxHashMap<String, Lookup>; 2],
    /// The regular and the heavy lookups.
    weights: [WeightLookups; 2],
    /// The `Cx`'s task pool, where the lookups run.
    pool: TaskPool,
    /// The OS comes before the bundled CJK and emoji faces (a `System`
    /// font set): a miss here is not the end of the chain.
    pub(crate) bundled_after: bool,
    /// A glyph of this `Cx`'s text waited for the installed-font index
    /// ([`Self::index_ready`] said no): the index's arrival redraws.
    index_waited: bool,
    prewarm: Prewarm,
    /// Whether the OS has fonts to look among: without them a miss is settled as it is asked.
    has_os_fonts: bool,
    /// What landed changed a text drawn before, whichever draw took it in: the
    /// signal hook redraws ([`Self::land`]).
    pending_redraw: bool,
}

impl SystemFallback {
    /// Under a `System` font set the installed-font index is built from now on, so the
    /// first miss finds it ready; other sets build it on the first glyph that waits for it.
    pub(crate) fn new(pool: TaskPool, bundled_after: bool) -> Self {
        let mut fallback = Self {
            lookups: FxHashMap::default(), emoji_lookups: Default::default(), weights: Default::default(), pool, bundled_after,
            index_waited: false, prewarm: Prewarm::NotStarted, pending_redraw: false,
            has_os_fonts: system_fonts::has_system_fonts(),
        };
        if bundled_after {
            fallback.start_prewarm();
        }
        fallback
    }

    /// Starts the background build of the installed-font index on the task pool, once.
    pub(crate) fn start_prewarm(&mut self) {
        if let Prewarm::NotStarted = self.prewarm {
            self.prewarm = match system_fonts::needs_prewarm().then(|| self.pool.submit(Class::Background, system_fonts::prewarm)) {
                Some(Ok(task)) => Prewarm::Running(task),
                _ => Prewarm::Done,
            };
        }
    }

    /// Whether the installed-font index is built, or never will be here; a no is
    /// a glyph that waits for it, starts its build if nothing did, and the
    /// index's arrival redraws for it (`index_waited`).
    pub(crate) fn index_ready(&mut self) -> bool {
        if system_fonts::index_ready() {
            return true;
        }
        self.start_prewarm();
        // No pool builds it (no workers): the lookups it serves are refused alike, nothing waits.
        let waits = matches!(self.prewarm, Prewarm::Running(_));
        self.index_waited |= waits;
        !waits
    }

    /// The lookups not taken in yet, on the task pool or waiting for it, and the
    /// index build while a glyph waits for it: loads in flight.
    pub(crate) fn in_flight(&self) -> usize {
        let index = self.index_waited && matches!(self.prewarm, Prewarm::Running(_));
        self.weights.iter().map(|weight| usize::from(weight.running.is_some()) + usize::from(!weight.queued.is_empty())).sum::<usize>()
            + usize::from(index)
    }

    /// The characters of `text` a bundled face of the family may be asked for now: under a
    /// `System` font set only those the OS was asked for and has no face for (an emoji cluster
    /// whole, when it has no colour face for it), otherwise all.
    pub(crate) fn bundled_may_take<'a>(&self, layouter: &mut Layouter, family_id: FontFamilyId, text: &'a str) -> Cow<'a, str> {
        let Some((_, bold)) = self.bundled_after.then(|| family_weight(layouter, family_id)).flatten() else {
            return Cow::Borrowed(text);
        };
        let mut exhausted = String::new();
        for cluster in text.graphemes(true) {
            if self.emoji_lookups[usize::from(bold)].get(cluster) == Some(&Lookup::Exhausted) {
                exhausted.push_str(cluster);
            } else {
                exhausted.extend(cluster.chars().filter(|&ch| self.lookups.get(&(ch, bold)) == Some(&Lookup::Exhausted)));
            }
        }
        if exhausted.len() == text.len() { Cow::Borrowed(text) } else { Cow::Owned(exhausted) }
    }

    #[cfg(test)]
    pub(crate) fn record_resolved_emoji_for_test(&mut self, cluster: &str) {
        self.record(false, Presentation::Emoji, cluster, Lookup::Resolved);
    }

    /// Takes the finished lookups and the index build in, for the signal hook: true when
    /// a text drawn before draws differently since it last said so, whichever draw took
    /// them in.
    pub(crate) fn land(&mut self, layouter: &mut Layouter) -> bool {
        self.take_in(layouter);
        std::mem::take(&mut self.pending_redraw)
    }

    /// Takes the finished lookups in: their faces join the families, and what was missed
    /// meanwhile goes to the pool. A text drawn before draws differently when a face
    /// joined, under a `System` font set when the bundled faces are next for a character,
    /// and when the index a glyph waited for is built (`pending_redraw`).
    fn take_in(&mut self, layouter: &mut Layouter) {
        let mut news = false;
        if matches!(&self.prewarm, Prewarm::Running(task) if task.is_finished()) {
            self.prewarm = Prewarm::Done;
            news |= self.index_waited;
        }
        for bold in [false, true] {
            let weight = &mut self.weights[usize::from(bold)];
            if let Some(result) = weight.running.as_mut().and_then(|(task, _)| task.try_take()) {
                let misses = weight.running.take().map(|(_, misses)| misses).unwrap_or_default();
                let answer = result.unwrap_or_else(|error| {
                    log!("text: the system font lookup failed ({error:?}); its characters draw without one");
                    let uncovered = misses.iter().flat_map(|(_, presentation, text)| lookup_units(*presentation, text).map(|unit| (unit.to_owned(), *presentation)));
                    Answer { found: Vec::new(), uncovered: uncovered.collect(), index_complete: true }
                });
                news |= self.take_answer(layouter, bold, answer, misses);
            }
            let weight = &mut self.weights[usize::from(bold)];
            if !weight.after_index.is_empty() && system_fonts::full_index_ready() {
                let after_index = std::mem::take(&mut weight.after_index);
                weight.queued.extend(after_index);
            }
            self.submit(layouter, bold);
        }
        self.pending_redraw |= news;
    }

    /// Takes a lookup's answer in: its faces join the families, and each character asked for
    /// is resolved, exhausted or, when the OS answered without its complete index, asked for
    /// again once the index is there (pending meanwhile). True when a text drawn before
    /// draws differently.
    fn take_answer(&mut self, layouter: &mut Layouter, bold: bool, answer: Answer, misses: Misses) -> bool {
        let mut news = false;
        // Answered without the complete index, the OS may still have a face: asked again once
        // the index is built, unless it cannot be.
        let retry = !answer.index_complete && {
            self.start_prewarm();
            matches!(self.prewarm, Prewarm::Running(_)) || system_fonts::full_index_ready()
        };
        let mut after_index = Misses::new();
        for (diagnostics, presentation, text) in misses {
            let mut later = String::new();
            for unit in lookup_units(presentation, &text) {
                let lookup = if !answer.uncovered.contains(&(unit.to_owned(), presentation)) {
                    Lookup::Resolved
                } else if !retry {
                    // An emoji a face found draws plain waits only for a bundled colour face.
                    if !answer.found.iter().any(|found| draws(&found.face, Presentation::Text, unit)) {
                        self.warn_uncovered(unit, &diagnostics);
                    }
                    news |= self.bundled_after;
                    Lookup::Exhausted
                } else {
                    later.push_str(unit);
                    continue;
                };
                self.record(bold, presentation, unit, lookup);
            }
            if !later.is_empty() {
                after_index.push((diagnostics, presentation, later));
            }
        }
        for found in answer.found {
            news |= join(layouter, found, bold);
        }
        if !after_index.is_empty() {
            // A glyph waits for the index: its arrival redraws and asks again.
            self.index_waited = true;
            self.weights[usize::from(bold)].after_index.extend(after_index);
        }
        news
    }

    /// Records where the lookup of a miss stands ([`lookup_units`]): of a character as text, or
    /// of an emoji cluster whole.
    fn record(&mut self, bold: bool, presentation: Presentation, unit: &str, lookup: Lookup) {
        match presentation {
            Presentation::Text => self.lookups.extend(unit.chars().map(|ch| ((ch, bold), lookup))),
            Presentation::Emoji => match self.emoji_lookups[usize::from(bold)].get_mut(unit) {
                Some(known) => *known = lookup,
                None => {
                    self.emoji_lookups[usize::from(bold)].insert(unit.to_owned(), lookup);
                }
            },
        }
    }

    fn warn_uncovered(&self, unit: &str, diagnostics: &FontDiagnostics) {
        let Some(ch) = unit.chars().find(|&ch| !needs_no_glyph(ch)) else {
            return;
        };
        if mark_missing_glyph_for_warning(&WARNED_MISSING_GLYPHS, ch) {
            if self.bundled_after {
                log!("{} (no system font; the bundled faces are next)", missing_glyph_message(ch, diagnostics));
            } else {
                log!("{} (no system font either)", missing_glyph_message(ch, diagnostics));
            }
        }
    }

    /// Asks the OS for the characters of `text` the family misses, on the task
    /// pool: the text draws without them until the answer lands, taken in by
    /// the signal hook it raises or by a draw. True when a face joined the
    /// families just now (lay the text out again); what that changes for other
    /// texts still redraws from the signal hook.
    pub(crate) fn request(&mut self, layouter: &mut Layouter, family_id: FontFamilyId, text: &str) -> bool {
        self.ask(layouter, family_id, text, false).0
    }

    /// The cluster of emoji presentation in `text` the bundled emoji face may be asked for (the
    /// first; under a `System` font set the first the OS has no colour face for), and whether
    /// the text awaits the OS's answer for one: under a `System` font set each such cluster no
    /// face of the family ahead of the bundled ones draws in colour is asked for before it is
    /// shaped, even where a text face covers it, and its answer redraws.
    pub(crate) fn request_emoji<'a>(&mut self, layouter: &mut Layouter, family_id: FontFamilyId, text: &'a str) -> (Option<&'a str>, bool) {
        let Some((start, cluster)) = text.grapheme_indices(true).find(|(_, cluster)| needs_emoji_presentation(cluster)) else {
            return (None, false);
        };
        if !self.bundled_after {
            return (Some(cluster), false);
        }
        let (_, pending, exhausted) = self.ask(layouter, family_id, &text[start..], true);
        (exhausted, pending)
    }

    /// [`Self::request`] for every cluster of `text`, or (`emoji_only`) for those of emoji
    /// presentation: whether a face joined the families just now, whether an answer one of
    /// the clusters waits for is pending, and the first emoji cluster the OS has no colour face for.
    fn ask<'a>(&mut self, layouter: &mut Layouter, family_id: FontFamilyId, text: &'a str, emoji_only: bool) -> (bool, bool, Option<&'a str>) {
        let generation = layouter.font_family_generation();
        self.take_in(layouter);
        let joined = layouter.font_family_generation() != generation;
        let Some((family, bold)) = (!text.is_ascii()).then(|| family_weight(layouter, family_id)).flatten() else {
            return (joined, false, None);
        };
        // Under a `System` font set a bundled face covers only what the OS has no face for.
        let ahead = &family.fonts()[..family.fonts().len() - family.bundled_fonts().len()];
        let (mut missed, mut emoji_clusters, mut index_pending, mut saw_pending, mut exhausted) = (String::new(), Vec::new(), false, false, None);
        for cluster in text.graphemes(true) {
            let is_emoji = self.bundled_after && needs_emoji_presentation(cluster);
            if emoji_only && !is_emoji {
                continue;
            }
            let presentation = if is_emoji { Presentation::Emoji } else { Presentation::Text };
            for unit in lookup_units(presentation, cluster) {
                let known = match presentation {
                    Presentation::Text => unit.chars().next().and_then(|ch| self.lookups.get(&(ch, bold))),
                    Presentation::Emoji => self.emoji_lookups[usize::from(bold)].get(unit),
                };
                if let Some(&lookup) = known {
                    saw_pending |= lookup == Lookup::Pending;
                    if is_emoji && lookup == Lookup::Exhausted {
                        exhausted.get_or_insert(cluster);
                    }
                    continue;
                }
                if ahead.iter().any(|font| font_draws(font, presentation, unit)) {
                    continue;
                }
                // The installed-font index is still being built in the background (Linux,
                // Windows, Android): asked again on the redraw it brings, never waited for here.
                if !self.index_ready() {
                    index_pending = true;
                    continue;
                }
                self.record(bold, presentation, unit, Lookup::Pending);
                match presentation {
                    Presentation::Text => missed.push_str(unit),
                    Presentation::Emoji => emoji_clusters.push(cluster),
                }
            }
        }
        let asked = !missed.is_empty() || !emoji_clusters.is_empty();
        let queued = &mut self.weights[usize::from(bold)].queued;
        if !missed.is_empty() {
            let family_text = queued.iter_mut()
                .find(|(diagnostics, presentation, _)| *presentation == Presentation::Text && diagnostics == family.diagnostics());
            match family_text {
                Some((_, _, chars)) => chars.push_str(&missed),
                None => queued.push((family.diagnostics().clone(), Presentation::Text, missed)),
            }
        }
        queued.extend(emoji_clusters.iter().map(|cluster| (family.diagnostics().clone(), Presentation::Emoji, cluster.to_string())));
        self.submit(layouter, bold);
        // Derive pending from post-submit weight state so a cluster refused by submit (even
        // if seen twice in the same text) is not left marked pending with no task running.
        let weight = &self.weights[usize::from(bold)];
        let pending = index_pending || ((asked || saw_pending) && (weight.running.is_some() || !weight.after_index.is_empty()));
        let emoji_lookups = &self.emoji_lookups[usize::from(bold)];
        let refused = emoji_clusters.into_iter().find(|&cluster| emoji_lookups.get(cluster) == Some(&Lookup::Exhausted));
        // Both are slices of `text`: the one first in it.
        let exhausted = exhausted.into_iter().chain(refused).min_by_key(|cluster| cluster.as_ptr());
        (joined, pending, exhausted)
    }

    /// Under a `System` font set, whether a bundled face of the family drew a character of
    /// `laidout` the OS was not asked for (the face came in for another): the OS goes first.
    pub(crate) fn bundled_drew_unasked(&self, layouter: &mut Layouter, family_id: FontFamilyId, laidout: &LaidoutText) -> bool {
        let Some((family, bold)) = self.bundled_after.then(|| family_weight(layouter, family_id)).flatten() else {
            return false;
        };
        let bundled = family.bundled_fonts();
        if bundled.is_empty() {
            return false;
        }
        let ahead = &family.fonts()[..family.fonts().len() - bundled.len()];
        let unasked = |cluster: &str| {
            if needs_emoji_presentation(cluster) {
                return !self.emoji_lookups[usize::from(bold)].contains_key(cluster)
                    && !ahead.iter().any(|font| font_draws(font, Presentation::Emoji, cluster));
            }
            cluster.chars().any(|ch| {
                !needs_no_glyph(ch)
                    && !self.lookups.contains_key(&(ch, bold))
                    && !ahead.iter().any(|font| font_draws(font, Presentation::Text, ch.encode_utf8(&mut [0; 4])))
            })
        };
        laidout.rows.iter().filter(|row| !row.text.is_ascii()).any(|row| {
            row.graphemes_of(|glyph| bundled.iter().any(|font| font.id() == glyph.font.id()))
                .any(unasked)
        })
    }

    /// Sends what `bold` families missed to the task pool unless a lookup of that weight is
    /// on it, leaving out what a face that joined since covers.
    fn submit(&mut self, layouter: &mut Layouter, bold: bool) {
        let weight = &mut self.weights[usize::from(bold)];
        if weight.running.is_some() || weight.queued.is_empty() {
            return;
        }
        let mut misses = std::mem::take(&mut weight.queued);
        if !self.has_os_fonts {
            self.exhaust(bold, &misses);
            return;
        }
        let known: Vec<FontId> = layouter.loader.system_fallbacks().iter().map(|(id, _)| *id).collect();
        let joined: Vec<_> = known.iter().map(|&id| layouter.loader.get_or_load_font(id).clone()).collect();
        for (_, presentation, text) in &mut misses {
            let presentation = *presentation;
            let covered = |unit: &str| joined.iter().any(|font| font_draws(font, presentation, unit));
            match presentation {
                Presentation::Text => text.retain(|ch| {
                    let covered = covered(ch.encode_utf8(&mut [0; 4]));
                    if covered {
                        self.lookups.insert((ch, bold), Lookup::Resolved);
                    }
                    !covered
                }),
                Presentation::Emoji => {
                    if covered(text) {
                        self.emoji_lookups[usize::from(bold)].insert(std::mem::take(text), Lookup::Resolved);
                    }
                }
            }
        }
        misses.retain(|(_, _, text)| !text.is_empty());
        // One OS query per script; the script-less characters (punctuation,
        // combining marks) go last, so a face found for their neighbours
        // covers them first. Each emoji cluster is a query of its own, after
        // the text's: its colour face follows their faces in the families.
        let mut groups: Vec<(Script, Presentation, String)> = Vec::new();
        for (_, presentation, text) in &misses {
            if *presentation == Presentation::Emoji {
                groups.push((Script::Common, Presentation::Emoji, text.clone()));
                continue;
            }
            for ch in text.chars() {
                let script = match fallback_script(ch) {
                    Script::Inherited | Script::Unknown => Script::Common,
                    script => script,
                };
                match groups.iter_mut().find(|(known, presentation, _)| *presentation == Presentation::Text && *known == script) {
                    Some((_, _, chars)) => chars.push(ch),
                    None => groups.push((script, Presentation::Text, ch.to_string())),
                }
            }
        }
        if groups.is_empty() {
            return;
        }
        groups.sort_by_key(|(script, presentation, _)| (*presentation == Presentation::Emoji, *script == Script::Common));
        match self.pool.submit(Class::Visible, move || resolve(groups, bold, &known, system_fonts::fallback_candidates)) {
            Ok(task) => self.weights[usize::from(bold)].running = Some((task, misses)),
            // No workers (a single-threaded web build): no OS fonts there either.
            Err(_) => self.exhaust(bold, &misses),
        }
    }

    /// Settles `misses` where there are no OS fonts to ask, and says once which characters no
    /// face draws.
    fn exhaust(&mut self, bold: bool, misses: &Misses) {
        let mut undrawn = String::new();
        for (_, presentation, text) in misses {
            for unit in lookup_units(*presentation, text) {
                self.record(bold, *presentation, unit, Lookup::Exhausted);
                undrawn.extend(unit.chars().find(|&ch| !needs_no_glyph(ch)
                    && mark_missing_glyph_for_warning(&WARNED_MISSING_GLYPHS, ch)));
            }
        }
        if !undrawn.is_empty() {
            let next = if self.bundled_after { "; the bundled faces are next" } else { "" };
            log!("text: no font of the families draws {undrawn:?}, and there are no system fonts{next}");
        }
    }
}

/// What a miss is looked up by: each character of a text that needs a glyph, or an emoji
/// cluster whole (`❌`, a keycap, a flag) when one of its characters does, which a face draws
/// only shaped whole: `#⃣` and `#️⃣`, or `🇺🇸` and `🇺🇳`, are looked up apart.
fn lookup_units(presentation: Presentation, text: &str) -> impl Iterator<Item = &str> + '_ {
    let mut chars = text.char_indices().filter(|&(_, ch)| !needs_no_glyph(ch)).map(move |(at, ch)| &text[at..at + ch.len_utf8()]);
    let whole = (presentation == Presentation::Emoji).then(|| chars.next().map(|_| text)).flatten();
    whole.into_iter().chain(chars.filter(move |_| presentation == Presentation::Text))
}

/// Whether `face` draws a unit of a miss ([`lookup_units`]) as `presentation` asks: a character,
/// or an emoji cluster in colour, shaped whole as the shaper draws it.
fn draws(face: &ParsedFontFace, presentation: Presentation, unit: &str) -> bool {
    match presentation {
        Presentation::Text => draws_characters(face, unit),
        Presentation::Emoji => has_color_bitmaps(face.face()) && draws_emoji_in_colour(face, unit),
    }
}

/// Whether `face` draws each character of `unit` that needs a glyph. A colour face may map one to a
/// glyph it has nothing to draw for (iOS's emoji are bitmaps we cannot read): that is not drawn. A
/// flag's letters may be blank alone: they are drawn when a flag is.
fn draws_characters(face: &ParsedFontFace, unit: &str) -> bool {
    let is_colour_face = has_color_bitmaps(face.face());
    unit.chars().filter(|&ch| !needs_no_glyph(ch)).all(|ch| {
        face.face().glyph_index(ch).is_some_and(|id| {
            !is_colour_face
                || colour_face_draws_glyph(face.face(), id)
                || matches!(ch, '\u{1F1E6}'..='\u{1F1FF}') && draws_emoji_in_colour(face, "\u{1F1FA}\u{1F1F8}")
        })
    })
}

/// [`draws`] for a face of the families, which shapes each emoji cluster once ([`Font::draws_emoji`]).
fn font_draws(font: &Font, presentation: Presentation, unit: &str) -> bool {
    match presentation {
        Presentation::Text => draws_characters(font.face().parsed(), unit),
        Presentation::Emoji => font.draws_emoji(unit),
    }
}

/// The family `family_id`, when known, and whether it is heavy ([`FontFamily::is_bold`]; its
/// OS faces are): a family with no face yet asks for its first at the regular weight.
fn family_weight(layouter: &mut Layouter, family_id: FontFamilyId) -> Option<(Rc<FontFamily>, bool)> {
    if !layouter.is_font_family_known(family_id) {
        return None;
    }
    let family = layouter.get_or_load_font_family(family_id);
    let bold = family.is_bold();
    Some((family, bold))
}

/// Joins a face the worker found to every family, loaded from the worker's
/// parse. False when it had joined already.
fn join(layouter: &mut Layouter, found: Found, bold: bool) -> bool {
    if layouter.loader.system_fallbacks().iter().any(|(known, _)| *known == found.id) {
        return false;
    }
    let what = match found.presentation {
        Presentation::Text => found.script.full_name(),
        Presentation::Emoji => "emoji",
    };
    log!("text: {} drawn with the system font {}#{}", what, found.font.path.display(), found.font.index);
    let face = FontFace::from_parsed(found.face);
    let definition = FontDefinition {
        data: face.data().clone(),
        index: found.font.index,
        ascender_fudge_in_ems: 0.0,
        descender_fudge_in_ems: 0.0,
        weight: (bold && found.has_wght).then_some(700.0),
        variations: Vec::new(),
    };
    layouter.add_system_fallback(found.id, definition, bold);
    layouter.loader.load_parsed_font(found.id, face);
    true
}

/// The OS lookup of every group, in order, on a worker: the candidates that draw some of
/// the group's characters, mapped and parsed, until every one is drawn or no candidate
/// draws the rest. A backend may name one face for the first characters alone (CoreText):
/// the rest is asked for again, so a face found for some never hides another from the rest, and
/// where that brings nothing the first character is asked for alone, then left undrawn.
/// An emoji cluster is asked for whole (its selector or keycap mark picks the OS's colour
/// face, CoreText's for `☝️` but not for `☝`) and takes a colour face; where no candidate has
/// one, the first that draws it plain joins too (the shaper tries the colour faces first).
/// `candidates` names the OS's faces for a text ([`system_fonts::fallback_candidates`]).
fn resolve(groups: Vec<(Script, Presentation, String)>, bold: bool, known: &[FontId], candidates: impl Fn(&str, bool) -> Vec<SystemFont>) -> Answer {
    // Read before asking: the index may complete while the backend answers.
    let index_complete = system_fonts::full_index_ready();
    let mut found: Vec<Found> = Vec::new();
    let mut asked: Vec<(String, Presentation)> = Vec::new();
    for (script, presentation, text) in groups {
        // Drawn by a face this lookup already found (marks, punctuation; an emoji cluster whole).
        let mut rest: Vec<&str> = lookup_units(presentation, &text).filter(|unit| !found.iter().any(|f| draws(&f.face, presentation, unit))).collect();
        asked.extend(rest.iter().map(|unit| (unit.to_string(), presentation)));
        // A candidate that draws none of the rest draws none of what is left of it later.
        let (mut tried, mut plain): (Vec<FontId>, Option<Found>) = (Vec::new(), None);
        let mut first_alone = false;
        while !rest.is_empty() {
            let before = rest.len();
            let query = match presentation {
                Presentation::Emoji => Cow::Borrowed(text.as_str()),
                // The text selector keeps CoreText from naming its emoji face.
                Presentation::Text if first_alone => Cow::Owned(format!("{}\u{FE0E}", rest[0])),
                Presentation::Text => Cow::Owned(rest.concat()),
            };
            for font in candidates(&query, bold) {
                let id = system_font_id(&font, bold);
                if known.contains(&id) || tried.contains(&id) || found.iter().any(|f| f.id == id) {
                    continue;
                }
                tried.push(id);
                let Some(face) = HostBuf::from_file_mmap_or_read(&font.path).ok().and_then(|data| ParsedFontFace::parse(data, font.index)) else {
                    continue;
                };
                let has_wght = face.face().variation_axes().into_iter().any(|axis| axis.tag.0 == u32::from_be_bytes(*b"wght"));
                let candidate = Found { id, script, presentation, font, face, has_wght };
                let left = rest.len();
                rest.retain(|unit| !draws(&candidate.face, presentation, unit));
                if rest.len() == left {
                    let is_plain = presentation == Presentation::Emoji && rest.iter().any(|unit| draws(&candidate.face, Presentation::Text, unit));
                    if is_plain && plain.is_none() {
                        plain = Some(candidate);
                    }
                    continue;
                }
                found.push(candidate);
                if rest.is_empty() {
                    break;
                }
            }
            if rest.len() < before {
                first_alone = false;
                continue;
            }
            // Only CoreText answers for the first characters alone; the others looked at them all.
            if presentation == Presentation::Emoji || !cfg!(target_vendor = "apple") {
                break;
            }
            if first_alone {
                rest.remove(0);
            }
            first_alone = !first_alone;
        }
        // No colour face draws the emoji: the face that draws it plain does, unless a bundled one can.
        found.extend(plain.filter(|_| !rest.is_empty()));
    }
    // A face found for a later group may draw an earlier one's characters (Han in a Hangul face).
    let uncovered = asked.into_iter().filter(|(unit, presentation)| !found.iter().any(|f| draws(&f.face, *presentation, unit))).collect();
    Answer { found, uncovered, index_complete }
}

fn system_font_id(font: &system_fonts::SystemFont, bold: bool) -> FontId {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    "system_fallback".hash(&mut hasher);
    font.path.hash(&mut hasher);
    font.index.hash(&mut hasher);
    bold.hash(&mut hasher);
    FontId::from(hasher.finish())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use {
        super::*,
        crate::{makepad_platform::Cx, text::{layouter::Settings, loader::FontFamilyDefinition}},
    };

    /// A `System` font set's fallback for a family of IBM Plex alone.
    fn plex_fallback(pool: TaskPool) -> (SystemFallback, Layouter, FontFamilyId) {
        let mut layouter = Layouter::new(Settings::default());
        let (font, family) = (FontId::from(0x5346_0001_u64), FontFamilyId::from(0x5346_0002_u64));
        layouter.define_font(font, FontDefinition {
            data: HostBuf::from_vec(include_bytes!("../../../widgets/resources/IBMPlexSans-Text.ttf").to_vec()),
            index: 0, ascender_fudge_in_ems: 0.0, descender_fudge_in_ems: 0.0, weight: None, variations: Vec::new(),
        });
        layouter.define_font_family(family, FontFamilyDefinition {
            font_ids: vec![font], expected_member_count: 1, diagnostics: Default::default(), after_system_fallbacks: 0,
        });
        (SystemFallback::new(pool, true), layouter, family)
    }

    /// A complete answer to `misses` that draws none of `uncovered`.
    fn answer(misses: &[(Presentation, &str)], uncovered: &[(&str, Presentation)]) -> (Answer, Misses) {
        let uncovered = uncovered.iter().map(|&(unit, presentation)| (unit.to_string(), presentation)).collect();
        (Answer { found: Vec::new(), uncovered, index_complete: true }, misses_of(misses))
    }

    fn misses_of(misses: &[(Presentation, &str)]) -> Misses {
        misses.iter().map(|&(presentation, text)| (FontDiagnostics::default(), presentation, text.to_string())).collect()
    }

    /// The bundled Noto Color Emoji, as the OS would name it.
    fn noto_emoji() -> SystemFont {
        SystemFont { path: std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../widgets/resources/NotoColorEmoji.ttf"), index: 0 }
    }

    /// An answer the OS gave before its index held every installed face (Windows and Android
    /// answer from their own tables meanwhile) exhausts nothing: what it had no face for waits
    /// and is asked for again once the index is there. Only a complete answer lets the bundled
    /// faces of a `System` font set take a character.
    #[test]
    fn an_answer_without_the_complete_index_is_asked_again() {
        let cx = Cx::new(Box::new(|_, _| {}));
        let (mut fallback, mut layouter, family) = plex_fallback(cx.task_pool());
        let (early, late) = ('\u{0E01}', '\u{0E02}');
        fallback.lookups.insert((early, false), Lookup::Pending);
        let (mut incomplete, misses) = answer(&[(Presentation::Text, "\u{0E01}")], &[("\u{0E01}", Presentation::Text)]);
        incomplete.index_complete = false;
        fallback.take_answer(&mut layouter, false, incomplete, misses);
        assert_eq!(fallback.lookups.get(&(early, false)), Some(&Lookup::Pending));
        assert_eq!(fallback.bundled_may_take(&mut layouter, family, "\u{0E01}"), "");
        fallback.take_in(&mut layouter);
        assert!(fallback.in_flight() > 0, "neither asked again nor waiting for the index");

        let (complete, misses) = answer(&[(Presentation::Text, "\u{0E02}")], &[("\u{0E02}", Presentation::Text)]);
        fallback.take_answer(&mut layouter, false, complete, misses);
        assert_eq!(fallback.lookups.get(&(late, false)), Some(&Lookup::Exhausted));
        assert_eq!(fallback.bundled_may_take(&mut layouter, family, "\u{0E02}"), "\u{0E02}");
    }

    /// Two keycaps of one mark are two lookups: the OS having no colour face for `#⃣` says
    /// nothing of `#️⃣`, which waits for an answer of its own. Asked for in one lookup, two flags
    /// of one first letter keep answers of their own.
    #[test]
    fn emoji_clusters_of_one_mark_are_looked_up_apart() {
        let cx = Cx::new(Box::new(|_, _| {}));
        let (mut fallback, mut layouter, family) = plex_fallback(cx.task_pool());
        let (plain, emoji) = ("#\u{20E3}", "#\u{FE0F}\u{20E3}");
        let (exhausted, misses) = answer(&[(Presentation::Emoji, plain)], &[(plain, Presentation::Emoji)]);
        fallback.take_answer(&mut layouter, false, exhausted, misses);
        assert_eq!(fallback.bundled_may_take(&mut layouter, family, plain), plain);
        assert_eq!(fallback.bundled_may_take(&mut layouter, family, emoji), "");
        let text = [plain, emoji].concat();
        assert_eq!(fallback.request_emoji(&mut layouter, family, &text), (Some(plain), true));

        let (us, un) = ("\u{1F1FA}\u{1F1F8}", "\u{1F1FA}\u{1F1F3}");
        let (one_flag, misses) = answer(&[(Presentation::Emoji, us), (Presentation::Emoji, un)], &[(un, Presentation::Emoji)]);
        fallback.take_answer(&mut layouter, false, one_flag, misses);
        assert_eq!(fallback.bundled_may_take(&mut layouter, family, &[us, un].concat()), un);
    }

    /// A face draws an emoji cluster only shaped whole, as the shaper draws it: Noto Color Emoji
    /// draws both keycaps of `#` but not `A⃣`, of the same mark. Neither one lookup nor, once
    /// the face joined, a later draw takes the mark for the keycap.
    #[test]
    fn an_emoji_cluster_is_drawn_only_by_a_face_that_shapes_it_whole() {
        let clusters = ["#\u{20E3}", "#\u{FE0F}\u{20E3}", "A\u{20E3}"];
        let groups = clusters.iter().map(|cluster| (Script::Common, Presentation::Emoji, cluster.to_string())).collect();
        let mut found = resolve(groups, false, &[], |_, _| vec![noto_emoji()]);
        found.index_complete = true;
        assert_eq!(found.found.len(), 1);
        assert_eq!(found.uncovered, FxHashSet::from_iter([("A\u{20E3}".to_string(), Presentation::Emoji)]));

        let cx = Cx::new(Box::new(|_, _| {}));
        let (mut fallback, mut layouter, family) = plex_fallback(cx.task_pool());
        let misses = clusters.map(|cluster| (Presentation::Emoji, cluster));
        fallback.take_answer(&mut layouter, false, found, misses_of(&misses));
        assert_eq!(fallback.bundled_may_take(&mut layouter, family, &clusters.concat()), "A\u{20E3}");
        assert_eq!(fallback.request_emoji(&mut layouter, family, "#\u{20E3}B\u{20E3}"), (None, true));
    }

    /// A `System` font set's fallback for a family with no face of its own yet (lazy bundled
    /// faces alone, none asked for).
    fn faceless_fallback(pool: TaskPool) -> (SystemFallback, Layouter, FontFamilyId) {
        let mut layouter = Layouter::new(Settings::default());
        let family = FontFamilyId::from(0x5346_0003_u64);
        layouter.define_font_family(family, FontFamilyDefinition {
            font_ids: Vec::new(), expected_member_count: 0, diagnostics: Default::default(), after_system_fallbacks: 0,
        });
        (SystemFallback::new(pool, true), layouter, family)
    }

    /// A family with no face of its own yet (lazy bundled faces alone, none asked for) asks the
    /// OS for its first `😀` at the regular weight: the colour face found becomes its first
    /// face, and where the OS has none the bundled emoji face may take it.
    #[test]
    fn a_family_without_a_face_yet_asks_for_its_first_emoji() {
        let smile = "\u{1F600}";
        let cx = Cx::new(Box::new(|_, _| {}));
        let (mut fallback, mut layouter, family) = faceless_fallback(cx.task_pool());
        assert_eq!(fallback.request_emoji(&mut layouter, family, smile), (None, true));
        let mut found = resolve(vec![(Script::Common, Presentation::Emoji, smile.to_string())], false, &[], |_, _| vec![noto_emoji()]);
        found.index_complete = true;
        fallback.take_answer(&mut layouter, false, found, misses_of(&[(Presentation::Emoji, smile)]));
        let shaped = layouter.get_or_load_font_family(family).get_or_shape(smile.into());
        assert!(!shaped.glyphs.is_empty() && shaped.glyphs.iter().all(|glyph| glyph.id != 0), "{:?}", shaped.glyphs);

        let (mut fallback, mut layouter, family) = faceless_fallback(TaskPool::closed());
        let (none, misses) = answer(&[(Presentation::Emoji, smile)], &[(smile, Presentation::Emoji)]);
        fallback.take_answer(&mut layouter, false, none, misses);
        assert_eq!(fallback.request_emoji(&mut layouter, family, smile), (Some(smile), false));
        assert_eq!(fallback.bundled_may_take(&mut layouter, family, smile), smile);
    }

    /// A pool that refuses the lookup (no workers) exhausts the emoji at once, and no answer will
    /// redraw for it: the layout that asked hands it to the bundled emoji face there and then,
    /// also where the installed-font index waits for a build no pool runs (Linux).
    #[test]
    fn a_refused_lookup_hands_the_emoji_to_the_bundled_face_at_once() {
        let (smile, cross) = ("\u{1F600}", "\u{274C}");
        let (mut fallback, mut layouter, family) = faceless_fallback(TaskPool::closed());
        assert_eq!(fallback.request_emoji(&mut layouter, family, smile), (Some(smile), false));
        assert_eq!(fallback.bundled_may_take(&mut layouter, family, smile), smile);
        // Repeated identical emoji in one request: the second sight must not stay pending.
        let (mut fallback2, mut layouter2, family2) = faceless_fallback(TaskPool::closed());
        assert_eq!(fallback2.request_emoji(&mut layouter2, family2, "\u{1F600}\u{1F600}"), (Some(smile), false));
        // Refused just now, ahead of one exhausted before: the first in the text.
        let text = [cross, smile].concat();
        assert_eq!(fallback.request_emoji(&mut layouter, family, &text), (Some(cross), false));
        assert_eq!(fallback.in_flight(), 0);
    }

    /// Without OS fonts a miss is settled in the layout that met it: no lookup, no load and no
    /// redraw, also with a task pool at hand.
    #[test]
    fn without_os_fonts_a_miss_is_settled_at_once() {
        let cx = Cx::new(Box::new(|_, _| {}));
        let (mut fallback, mut layouter, family) = plex_fallback(cx.task_pool());
        fallback.has_os_fonts = false;
        fallback.prewarm = Prewarm::Done;
        assert!(!fallback.request(&mut layouter, family, "\u{0641}\u{0627}"));
        assert_eq!(fallback.bundled_may_take(&mut layouter, family, "\u{0641}\u{0627}"), "\u{0641}\u{0627}");
        assert_eq!(fallback.request_emoji(&mut layouter, family, "\u{1F600}"), (Some("\u{1F600}"), false));
        assert_eq!(fallback.in_flight(), 0);
        assert!(!fallback.land(&mut layouter));
    }

    /// A combining mark (`x̅`, `x` + U+0305) drawn by a bundled face that came in for another text
    /// must still trigger an OS lookup even when the base scalar `x` is already in `lookups`.
    #[test]
    fn bundled_combining_mark_is_asked_even_when_base_was_known() {
        let mut layouter = Layouter::new(Settings::default());
        let (plex, wenkai, family) = (FontId::from(0x5346_0011_u64), FontId::from(0x5346_0012_u64), FontFamilyId::from(0x5346_0013_u64));
        let resources = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../widgets/resources");
        for (id, file) in [(plex, "IBMPlexSans-Text.ttf"), (wenkai, "LXGWWenKaiRegular.ttf")] {
            layouter.define_font(id, FontDefinition {
                data: HostBuf::from_file_mmap_or_read(resources.join(file)).unwrap(),
                index: 0, ascender_fudge_in_ems: 0.0, descender_fudge_in_ems: 0.0, weight: None, variations: Vec::new(),
            });
        }
        layouter.define_font_family(family, FontFamilyDefinition {
            font_ids: vec![plex, wenkai], expected_member_count: 2, diagnostics: Default::default(), after_system_fallbacks: 1,
        });
        let laidout = layouter.get_or_layout(crate::text::layouter::BorrowedLayoutParams {
            text: "x\u{0305}",
            style: crate::text::layouter::Style { font_family_id: family, font_size_in_pts: 12.0, color: None },
            options: Default::default(),
        });
        let mut fallback = SystemFallback::new(TaskPool::closed(), true);
        fallback.lookups.insert(('x', false), Lookup::Resolved);
        assert!(fallback.bundled_drew_unasked(&mut layouter, family, &laidout));
        assert!(!fallback.request(&mut layouter, family, "x\u{0305}"));
        assert!(!fallback.bundled_drew_unasked(&mut layouter, family, &laidout));
    }

    /// In `😀❌` with a colour face for `😀` only, the bundled emoji face is asked for `❌`.
    #[test]
    fn the_bundled_emoji_face_is_asked_for_the_cluster_the_os_has_no_colour_face_for() {
        let (mut fallback, mut layouter, family) = plex_fallback(TaskPool::closed());
        let misses = [(Presentation::Emoji, "\u{1F600}"), (Presentation::Emoji, "\u{274C}")];
        let (partial, misses) = answer(&misses, &[("\u{274C}", Presentation::Emoji)]);
        fallback.take_answer(&mut layouter, false, partial, misses);
        assert_eq!(fallback.request_emoji(&mut layouter, family, "\u{1F600}\u{274C}"), (Some("\u{274C}"), false));
        assert_eq!(fallback.bundled_may_take(&mut layouter, family, "\u{1F600}\u{274C}"), "\u{274C}");
    }

    /// An emoji no candidate has a colour face for takes the first that draws it plain, and stays
    /// the bundled colour face's to take; a colour face leaves the plain one out.
    #[test]
    fn an_emoji_without_a_colour_face_takes_one_that_draws_it_plain() {
        let resources = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../widgets/resources");
        let face = |file: &str| SystemFont { path: resources.join(file), index: 0 };
        let baseball = || vec![(Script::Common, Presentation::Emoji, "\u{26BE}".to_string())];
        let paths = |answer: &Answer| answer.found.iter().map(|found| found.font.path.clone()).collect::<Vec<_>>();
        // IBM Plex has no `⚾`, LXGW WenKai a plain one, Noto Color Emoji a colour one.
        let colour = resolve(baseball(), false, &[], |_, _| vec![face("LXGWWenKaiRegular.ttf"), face("NotoColorEmoji.ttf")]);
        assert_eq!(paths(&colour), [resources.join("NotoColorEmoji.ttf")]);
        assert!(colour.uncovered.is_empty());
        let plain = resolve(baseball(), false, &[], |_, _| vec![face("IBMPlexSans-Text.ttf"), face("LXGWWenKaiRegular.ttf")]);
        assert_eq!(paths(&plain), [resources.join("LXGWWenKaiRegular.ttf")]);

        let (mut fallback, mut layouter, family) = plex_fallback(TaskPool::closed());
        let misses = vec![(FontDiagnostics::default(), Presentation::Emoji, "\u{26BE}".to_string())];
        fallback.take_answer(&mut layouter, false, plain, misses);
        assert_eq!(layouter.loader.system_fallbacks().len(), 1);
        assert_eq!(fallback.bundled_may_take(&mut layouter, family, "\u{26BE}"), "\u{26BE}");
    }

    /// IBM Plex Sans as a colour face: an `sbix` table with a PNG for `é`, a bitmap in a format we
    /// do not read for `ñ` and none for the rest, with or without Plex's own outlines.
    fn plex_with_bitmaps(with_outlines: bool) -> ParsedFontFace {
        let plex = include_bytes!("../../../widgets/resources/IBMPlexSans-Text.ttf");
        let be = |at: usize, len: usize| plex[at..at + len].iter().fold(0, |n, &byte| n << 8 | usize::from(byte));
        let mut tables: Vec<([u8; 4], Vec<u8>)> = (0..be(4, 2)).map(|i| 12 + 16 * i).map(|record| {
            let (offset, len) = (be(record + 8, 4), be(record + 12, 4));
            (plex[record..record + 4].try_into().unwrap(), plex[offset..offset + len].to_vec())
        }).filter(|(tag, _)| with_outlines || tag != b"glyf").collect();

        let face = ttf_parser::Face::parse(plex, 0).unwrap();
        let bitmap = |ch: char| match ch {
            // A PNG up to its size, which is all that is read here: 1 by 1.
            'é' => b"\0\0\0\0png \x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0".to_vec(),
            _ => b"\0\0\0\0emjc\0\0\0\0".to_vec(),
        };
        let bitmaps = ['é', 'ñ'].map(|ch| (face.glyph_index(ch).unwrap().0, bitmap(ch)));
        // One strike of 64 pixels per em: where each glyph's bitmap starts, then the bitmaps.
        let glyphs = face.number_of_glyphs();
        let mut strike = vec![0, 64, 0, 72];
        let mut data = Vec::new();
        for id in 0..=glyphs {
            strike.extend((4 + 4 * (u32::from(glyphs) + 1) + data.len() as u32).to_be_bytes());
            data.extend(bitmaps.iter().filter(|(glyph, _)| *glyph == id).flat_map(|(_, bytes)| bytes));
        }
        tables.push((*b"sbix", [&[0, 1, 0, 1, 0, 0, 0, 1, 0, 0, 0, 12][..], &strike, &data].concat()));
        tables.sort_by_key(|(tag, _)| *tag);

        let mut font = [&plex[..4], &(tables.len() as u16).to_be_bytes(), &[0; 6]].concat();
        let mut offset = 12 + 16 * tables.len();
        for (tag, table) in &tables {
            font.extend([&tag[..], &[0; 4], &(offset as u32).to_be_bytes(), &(table.len() as u32).to_be_bytes()].concat());
            offset += table.len().next_multiple_of(4);
        }
        for (_, mut table) in tables {
            table.resize(table.len().next_multiple_of(4), 0);
            font.extend(table);
        }
        ParsedFontFace::parse(HostBuf::from_vec(font), 0).unwrap()
    }

    /// A colour face draws a character by a bitmap we can read or, where it has no bitmap, by an
    /// outline: a face with both keeps its outline-only letters (`ü`), and the outline beside a
    /// bitmap we cannot read (`ñ`) does not count.
    #[test]
    fn a_colour_face_draws_what_it_has_a_bitmap_or_an_outline_for() {
        let drawn = |face: &ParsedFontFace| ["é", "ñ", "ü", "\u{0E01}"].map(|unit| draws(face, Presentation::Text, unit));
        let both = plex_with_bitmaps(true);
        assert!(has_color_bitmaps(both.face()));
        assert_eq!(drawn(&both), [true, false, true, false]);
        assert_eq!(drawn(&plex_with_bitmaps(false)), [true, false, false, false]);

        let noto = ParsedFontFace::parse(HostBuf::from_file_mmap_or_read(&noto_emoji().path).unwrap(), 0).unwrap();
        for unit in ["\u{1F600}", "\u{1F1FA}", "\u{20E3}"] {
            assert!(draws(&noto, Presentation::Text, unit), "{unit:?}");
        }
    }

    /// CoreText names a face for the first characters of a text alone: one no font draws hides
    /// none of those after it.
    #[cfg(target_vendor = "apple")]
    #[test]
    fn a_character_no_font_draws_does_not_hide_the_rest() {
        let plex = SystemFont { path: std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../widgets/resources/IBMPlexSans-Text.ttf"), index: 0 };
        let first_only = |text: &str, _: bool| if text.starts_with('é') { vec![plex.clone()] } else { Vec::new() };
        let answer = resolve(vec![(Script::Common, Presentation::Text, "\u{0E01}\u{0E02}é\u{0E03}".to_string())], false, &[], first_only);
        assert_eq!(answer.found.len(), 1);
        assert_eq!(answer.uncovered, FxHashSet::from_iter(["\u{0E01}", "\u{0E02}", "\u{0E03}"].map(|unit| (unit.to_string(), Presentation::Text))));
    }
}
