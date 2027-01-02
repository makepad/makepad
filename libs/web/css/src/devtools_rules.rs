#![forbid(unsafe_code)]

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuleOriginKind {
    UserAgent,
    PresentationalHint,
    InlineStyleTag(usize),
    ExternalStylesheet(String),
    AdoptedStylesheet(usize),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchedDecl {
    pub name: String,
    pub value: String,
    pub important: bool,
    pub overridden: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchedRuleInfo {
    pub selector: String,
    pub specificity: (u32, u32, u32),
    pub origin: RuleOriginKind,
    pub media_text: Option<String>,
    pub layer_name: Option<String>,
    pub declarations: Vec<MatchedDecl>,
}

/// Optional per-rule selector counter table, allocated ONLY while profiler is recording.
#[derive(Clone, Debug, Default)]
pub struct SelectorProfile {
    /// Indexed by `StyleEngine::rules.rules` index.
    pub slots: Vec<SelectorProfSlot>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SelectorProfSlot {
    pub candidates: u64,
    pub bloom_rejected: u64,
    pub full_checks: u64,
    pub matches: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HotSelectorStat {
    pub selector: String,
    pub source: String,
    pub candidates: u64,
    pub bloom_rejected: u64,
    pub full_checks: u64,
    pub matches: u64,
}

use crate::cascade_match::{SelectorEvent, SelectorSink};
use crate::engine::{RuleSet, StyleEngine};
use crate::media::{Condition, MediaCmp, MediaFeature, MediaQueryList, MediaType, MediaValue};
use crate::parser::Declaration;
use crate::scoping::ShadowStyleCtx;
use crate::scratch::{Sources, StyleScratch};
use crate::selector::{
    AttrCase, AttrOp, Combinator, ComplexSelector, Compound, NsPrefix, PseudoClass, SelectorElement,
    SelectorList, SimpleSelector,
};
use crate::shorthand::{prepare_block, trim, Prepared};
use crate::tokenizer::serialize;
use crate::{ContainerScope, ViewportCtx};
use std::cmp::Reverse;
use std::collections::HashSet;
use std::sync::Mutex;

impl RuleOriginKind {
    /// A short name for lists: the sheet's URL, or which `<style>` or adopted sheet it is.
    pub fn label(&self) -> String {
        match self {
            Self::UserAgent => "user agent stylesheet".into(),
            Self::PresentationalHint => "presentational hints".into(),
            Self::InlineStyleTag(n) => format!("<style> #{n}"),
            Self::ExternalStylesheet(url) => url.clone(),
            Self::AdoptedStylesheet(n) => format!("adopted stylesheet #{n}"),
        }
    }
}

impl SelectorProfile {
    pub(crate) fn record(&mut self, rule: u32, event: SelectorEvent) {
        let rule = rule as usize;
        if self.slots.len() <= rule {
            self.slots.resize(rule + 1, SelectorProfSlot::default());
        }
        let slot = &mut self.slots[rule];
        match event {
            SelectorEvent::Candidate => slot.candidates += 1,
            SelectorEvent::BloomRejected => slot.bloom_rejected += 1,
            SelectorEvent::FullCheck => slot.full_checks += 1,
            SelectorEvent::Matched => slot.matches += 1,
        }
    }
}

impl SelectorSink for &mut SelectorProfile {
    fn count(&mut self, rule: u32, event: SelectorEvent) {
        self.record(rule, event);
    }
}

impl SelectorSink for &mut Vec<(u32, SelectorEvent)> {
    fn count(&mut self, rule: u32, event: SelectorEvent) {
        self.push((rule, event));
    }
}

fn push_nth(out: &mut String, a: i32, b: i32) {
    match (a, b) {
        (0, b) => out.push_str(&b.to_string()),
        (a, b) => {
            match a {
                1 => {}
                -1 => out.push('-'),
                a => out.push_str(&a.to_string()),
            }
            out.push('n');
            if b != 0 {
                out.push_str(&format!("{b:+}"));
            }
        }
    }
}

fn push_list(out: &mut String, list: &SelectorList) {
    for (i, selector) in list.selectors.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        push_complex(out, selector);
    }
}

fn combinator_text(c: Combinator) -> &'static str {
    match c {
        Combinator::Descendant => " ",
        Combinator::Child => " > ",
        Combinator::NextSibling => " + ",
        Combinator::SubsequentSibling => " ~ ",
    }
}

fn push_pseudo(out: &mut String, pseudo: &PseudoClass) {
    use PseudoClass as P;
    let nth = |out: &mut String, name: &str, a: i32, b: i32, of: Option<&SelectorList>| {
        out.push_str(name);
        push_nth(out, a, b);
        if let Some(of) = of {
            out.push_str(" of ");
            push_list(out, of);
        }
        out.push(')');
    };
    let list = |out: &mut String, name: &str, l: &SelectorList| {
        out.push_str(name);
        push_list(out, l);
        out.push(')');
    };
    let plain = match pseudo {
        P::FirstChild => ":first-child",
        P::LastChild => ":last-child",
        P::OnlyChild => ":only-child",
        P::FirstOfType => ":first-of-type",
        P::LastOfType => ":last-of-type",
        P::OnlyOfType => ":only-of-type",
        P::Hover => ":hover",
        P::Active => ":active",
        P::Focus => ":focus",
        P::FocusVisible => ":focus-visible",
        P::FocusWithin => ":focus-within",
        P::Checked => ":checked",
        P::Disabled => ":disabled",
        P::Enabled => ":enabled",
        P::Required => ":required",
        P::Optional => ":optional",
        P::Valid => ":valid",
        P::Invalid => ":invalid",
        P::ReadOnly => ":read-only",
        P::ReadWrite => ":read-write",
        P::Link | P::RelativeLink => ":link",
        P::Visited | P::RelativeVisited => ":visited",
        P::AnyLink => ":any-link",
        P::LinkTo(location) => {
            out.push_str(":link-to(");
            out.push_str(&location.css());
            return out.push(')');
        }
        P::Root => ":root",
        P::Scope => ":scope",
        P::Target => ":target",
        P::Modal => ":modal",
        P::PopoverOpen => ":popover-open",
        P::Open => ":open",
        P::Empty => ":empty",
        P::Defined => ":defined",
        P::AnimatedImage => ":animated-image",
        P::Meter(crate::ua::MeterRegion::Optimum) => ":optimum",
        P::Meter(crate::ua::MeterRegion::Suboptimum) => ":suboptimum",
        P::Meter(crate::ua::MeterRegion::EvenLessGood) => ":even-less-good",
        P::CustomState(name) => {
            out.push_str(":state(");
            out.push_str(&crate::css_escape(name));
            return out.push(')');
        }
        P::Fullscreen => ":fullscreen",
        P::TargetCurrent => ":target-current",
        P::TargetBefore => ":target-before",
        P::TargetAfter => ":target-after",
        P::HighlightName(name) => {
            out.push('(');
            out.push_str(&crate::css_escape(name));
            return out.push(')');
        }
        P::SearchCurrent(true) => ":current",
        P::SearchCurrent(false) => ":not(:current)",
        P::Dir(crate::style::Direction::Ltr) => ":dir(ltr)",
        P::Dir(crate::style::Direction::Rtl) => ":dir(rtl)",
        // The parser keeps no name for a pseudo-class whose state the engine does not track.
        P::PlaceholderShown => ":placeholder-shown",
        P::Indeterminate => ":indeterminate",
        P::Default => ":default",
        P::InRange => ":in-range",
        P::OutOfRange => ":out-of-range",
        P::Never => ":-untracked",
        P::Host(None) => ":host",
        P::NthChild { a, b, of } => return nth(out, ":nth-child(", *a, *b, of.as_ref()),
        P::NthLastChild { a, b, of } => return nth(out, ":nth-last-child(", *a, *b, of.as_ref()),
        P::NthOfType { a, b } => return nth(out, ":nth-of-type(", *a, *b, None),
        P::NthLastOfType { a, b } => return nth(out, ":nth-last-of-type(", *a, *b, None),
        P::Not(l) => return list(out, ":not(", l),
        P::Is(l) => return list(out, ":is(", l),
        P::Where(l) => return list(out, ":where(", l),
        P::HasSlotted(None) => ":has-slotted",
        P::HasSlotted(Some(l)) => return list(out, ":has-slotted(", l),
        P::HostContext(compound) => {
            out.push_str(":host-context(");
            push_compound(out, compound);
            return out.push(')');
        }
        P::Host(Some(compound)) => {
            out.push_str(":host(");
            push_compound(out, compound);
            return out.push(')');
        }
        P::Has(relative) => {
            out.push_str(":has(");
            for (i, r) in relative.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                if r.leading != Combinator::Descendant {
                    out.push_str(combinator_text(r.leading).trim_start());
                }
                push_complex(out, &r.selector);
            }
            return out.push(')');
        }
        P::Lang(ranges) => return out.push_str(&format!(":lang({})", ranges.join(", "))),
        P::Heading(levels) if levels.is_empty() => ":heading",
        P::Heading(levels) => {
            let levels: Vec<String> = levels.iter().map(i32::to_string).collect();
            return out.push_str(&format!(":heading({})", levels.join(", ")));
        }
    };
    out.push_str(plain);
}

fn push_compound(out: &mut String, compound: &Compound) {
    for simple in &compound.simples {
        match simple {
            // A default namespace's implied universal selector is not written.
            SimpleSelector::Universal(NsPrefix::Named(_)) if compound.simples.len() > 1 => {}
            SimpleSelector::Universal(ns) => out.push_str(if *ns == NsPrefix::None { "|*" } else { "*" }),
            SimpleSelector::Type(ns, name) => {
                if *ns == NsPrefix::None {
                    out.push('|');
                }
                out.push_str(name);
            }
            SimpleSelector::Id(id) => {
                out.push('#');
                out.push_str(id);
            }
            SimpleSelector::Class(class) => {
                out.push('.');
                out.push_str(class);
            }
            SimpleSelector::Attr { ns, name, authored, op, value, case } => {
                let op = match op {
                    AttrOp::ClassPrefix => {
                        out.push('.');
                        out.push_str(&crate::cssom::css_escape(value));
                        out.push('*');
                        continue;
                    }
                    AttrOp::Exists => "",
                    AttrOp::Equals => "=",
                    AttrOp::Includes => "~=",
                    AttrOp::DashMatch => "|=",
                    AttrOp::Prefix => "^=",
                    AttrOp::Suffix => "$=",
                    AttrOp::Substring => "*=",
                };
                out.push('[');
                if *ns == NsPrefix::Any {
                    out.push_str("*|");
                }
                out.push_str(authored.as_deref().unwrap_or(name));
                if !op.is_empty() {
                    out.push_str(&format!("{op}\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\"")));
                    out.push_str(match case {
                        AttrCase::Default => "",
                        AttrCase::Insensitive => " i",
                        AttrCase::Sensitive => " s",
                    });
                }
                out.push(']');
            }
            SimpleSelector::Pseudo(pseudo) => push_pseudo(out, pseudo),
            // Written after the pseudo-element: `push_complex` adds them there.
            SimpleSelector::PostPseudo(_) => {}
        }
    }
}

/// Source order: `compounds` runs from the subject leftwards, and each compound's combinator
/// joins it to its left neighbour.
fn push_complex(out: &mut String, selector: &ComplexSelector) {
    let start = out.len();
    for (i, compound) in selector.compounds.iter().enumerate().rev() {
        push_compound(out, compound);
        if i > 0 {
            out.push_str(combinator_text(selector.compounds[i - 1].combinator));
        }
    }
    if let Some(part) = &selector.part {
        out.push_str("::part(");
        for (i, name) in part.names.iter().enumerate() {
            if i > 0 { out.push(' '); }
            out.push_str(&crate::css_escape(name));
        }
        out.push(')');
        for s in &part.state {
            if let SimpleSelector::Pseudo(p) = s { push_pseudo(out, p); }
        }
    }
    if let Some(slotted) = &selector.slotted {
        out.push_str("::slotted(");
        push_compound(out, slotted);
        out.push(')');
    }
    if let Some(pseudo) = selector.pseudo_element {
        out.push_str(pseudo.css_name());
        for pc in selector.post_pseudo_classes() {
            push_pseudo(out, pc);
        }
    }
    if out.len() == start {
        out.push('*');
    }
}

fn push_condition(out: &mut String, condition: &Condition<MediaFeature>, nested: bool) {
    let group = |out: &mut String, terms: &[Condition<MediaFeature>], word: &str| {
        if nested {
            out.push('(');
        }
        for (i, term) in terms.iter().enumerate() {
            if i > 0 {
                out.push_str(word);
            }
            push_condition(out, term, true);
        }
        if nested {
            out.push(')');
        }
    };
    match condition {
        Condition::Leaf(feature) => {
            let op = match feature.cmp {
                MediaCmp::Bool => "",
                MediaCmp::Eq => ":",
                MediaCmp::Ge => " >=",
                MediaCmp::Le => " <=",
                MediaCmp::Gt => " >",
                MediaCmp::Lt => " <",
            };
            let value = match &feature.value {
                MediaValue::None => String::new(),
                MediaValue::Length(px) => format!("{px}px"),
                MediaValue::Number(n) | MediaValue::Ratio(n) => n.to_string(),
                MediaValue::Resolution(dppx) => format!("{dppx}dppx"),
                MediaValue::Ident(word) => word.clone(),
                MediaValue::Dynamic(tokens) => serialize(trim(tokens)),
            };
            out.push_str(&if op.is_empty() { format!("({})", feature.name) } else { format!("({}{op} {value})", feature.name) });
        }
        Condition::Not(inner) => {
            out.push_str(if nested { "(not " } else { "not " });
            push_condition(out, inner, true);
            if nested {
                out.push(')');
            }
        }
        Condition::And(terms) => group(out, terms, " and "),
        Condition::Or(terms) => group(out, terms, " or "),
        Condition::Invalid => out.push_str("(invalid)"),
        Condition::Unknown => out.push_str("(unknown)"),
    }
}

/// A media query list as text, with range features in Media Queries 4 form (`width >= 600px`).
pub(crate) fn media_text(list: &MediaQueryList) -> String {
    let mut out = String::new();
    for (i, query) in list.queries.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        if query.negated {
            out.push_str("not ");
        }
        let media_type = match query.media_type {
            MediaType::All if query.condition.is_some() && !query.negated => "",
            MediaType::All => "all",
            MediaType::Screen => "screen",
            MediaType::Print => "print",
            MediaType::Unknown => "unknown",
        };
        out.push_str(media_type);
        if let Some(condition) = &query.condition {
            if !media_type.is_empty() {
                out.push_str(" and ");
            }
            push_condition(&mut out, condition, !media_type.is_empty());
        }
    }
    if out.is_empty() { "all".into() } else { out }
}

/// The property a prepared declaration sets. A logical property is named by the physical one
/// it maps to in horizontal left-to-right text.
fn prepared_name(prepared: &Prepared) -> String {
    match prepared {
        Prepared::Longhand(id, _) | Prepared::Color(id, ..) | Prepared::CssWide(id, _) | Prepared::Fast(id, _) => id.name().into(),
        Prepared::Logical(logical, _) => logical.resolve(Default::default()).name().into(),
        Prepared::Custom(custom) => custom.name.to_string(),
        Prepared::WithVar(var) => var.name.to_string(),
    }
}

impl StyleEngine {
    pub(crate) fn note_media(&mut self, parent: u32, chain: u32, own: String) {
        if chain as usize > self.media_texts.len() {
            let outer = self.media_texts.get((parent as usize).wrapping_sub(1));
            let text = match outer {
                Some(outer) => format!("{outer} and {own}"),
                None => own,
            };
            self.media_texts.push(text);
        }
    }

    pub(crate) fn note_layer(&mut self, parent: u32, layer: u32, path: &[String]) {
        let layer = layer as usize;
        if self.layer_names.len() <= layer {
            self.layer_names.resize(layer + 1, String::new());
        }
        if self.layer_names[layer].is_empty() {
            let own = if path.is_empty() { "(anonymous)".to_string() } else { path.join(".") };
            self.layer_names[layer] = match self.layer_names.get(parent as usize).filter(|p| !p.is_empty()) {
                Some(outer) => format!("{outer}.{own}"),
                None => own,
            };
        }
    }

    /// Names the source of the author sheet added `ordinal`-th (from zero), for sheets that
    /// were added without one.
    pub fn set_sheet_source(&mut self, ordinal: usize, source: RuleOriginKind) {
        if let Some(slot) = self.sheet_sources.get_mut(ordinal + 1) {
            *slot = source;
        }
        self.touch();
    }

    /// Author sheets added so far.
    pub fn author_sheet_count(&self) -> usize {
        self.sheet_sources.len() - 1
    }

    /// Arms or disarms the selector profiler. Armed, every cascade this engine runs counts its
    /// candidate rules; disarmed (the default) the counters do not exist.
    pub fn set_selector_profiling(&mut self, on: bool) {
        match (on, self.selector_profile.is_some()) {
            (true, false) => self.selector_profile = Some(Mutex::new(SelectorProfile::default())),
            (false, true) => self.selector_profile = None,
            _ => {}
        }
        self.touch();
    }

    /// The counters gathered since the profiler was armed, or `None` when it is not.
    pub fn selector_profile(&self) -> Option<SelectorProfile> {
        let shared = self.selector_profile.as_ref()?;
        Some(shared.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }

    /// Runs the cascade's rule matching for `el` and counts each candidate rule into `profile`;
    /// with `None` it matches and writes nothing. Returns how many of this engine's rules matched.
    pub fn profile_selector_matching<E: SelectorElement>(
        &self,
        el: E,
        vp: ViewportCtx,
        hints: Option<&RuleSet>,
        shadow: ShadowStyleCtx<'_, E>,
        containers: ContainerScope<'_>,
        profile: Option<&mut SelectorProfile>,
    ) -> usize {
        let mut scratch = StyleScratch::new();
        match profile {
            Some(profile) => self.collect_cascade_into(el, None, containers.queries(vp, None, None), None, hints, &shadow, None, &mut scratch, profile),
            None => self.collect_cascade_into(el, None, containers.queries(vp, None, None), None, hints, &shadow, None, &mut scratch, ()),
        };
        scratch.matched.len()
    }

    /// A selector as source text, compounds left to right.
    pub fn format_selector(selector: &ComplexSelector) -> String {
        let mut out = String::new();
        push_complex(&mut out, selector);
        out
    }

    /// The rules that match `el` and its inline declarations, as the cascade orders them.
    ///
    /// Returns the inline declarations as written, and the matched rules from the highest
    /// cascade precedence to the lowest (a rule stands where its strongest declaration does).
    /// A rule's declarations are the longhands the engine stores for it, normal ones first.
    /// `overridden` marks a declaration that a stronger one for the same longhand beats; an
    /// inline declaration is overridden when every longhand it sets is, or when it is invalid.
    /// `var()` shorthands are compared by their own name, and `revert` is not followed.
    ///
    /// Cost: one cascade collection for the element plus O(declarations); nothing is cached.
    pub fn inspect_matched_rules<E: SelectorElement>(
        &self,
        el: E,
        inline: &[Declaration],
        vp: ViewportCtx,
        hints: Option<&RuleSet>,
        shadow: ShadowStyleCtx<'_, E>,
        containers: ContainerScope<'_>,
    ) -> (Vec<MatchedDecl>, Vec<MatchedRuleInfo>) {
        let inline_block = (!inline.is_empty()).then(|| prepare_block(inline));
        let mut scratch = StyleScratch::new();
        let collected =
            self.collect_cascade_into(el, None, containers.queries(vp, None, None), inline_block.as_ref(), hints, &shadow, None, &mut scratch, ());
        if collected.is_none() {
            return (Vec::new(), Vec::new());
        }
        let host = shadow.host_engine.map(|(e, _)| e);
        let slot = shadow.slotted_engine.map(|(e, _)| e);
        let sources = Sources {
            doc: &self.rules, pres_hints: &self.pres_hints, hints, inline: inline_block.as_ref(), parts: shadow.parts,
            host: host.map(|e| &e.rules), slot: slot.map(|e| &e.rules),
        };
        // Contexts 0 (user agent) and 4 (author) both index this engine's rules.
        let context = |c: usize| if c == 4 { 0 } else { c };
        let mut won: HashSet<String> = HashSet::new();
        let mut lost: HashSet<(usize, u32, bool, usize)> = HashSet::new();
        let mut order: Vec<(usize, u32)> = Vec::new();
        for &(index, stage) in scratch.seq.iter().rev() {
            let key = (context(stage.context), stage.rule_id);
            if !won.insert(prepared_name(sources.declaration((index, stage)))) {
                lost.insert((key.0, key.1, stage.important, index));
            }
            if stage.context != 5 && !order.contains(&key) {
                order.push(key);
            }
        }
        let mut next = [0usize; 2];
        let inline_decls = inline.iter().map(|d| {
            // The inline block lists each declaration's longhands one after another.
            let own = prepare_block(std::slice::from_ref(d));
            let count = if d.important { own.important.len() } else { own.normal.len() };
            let start = next[usize::from(d.important)];
            next[usize::from(d.important)] += count;
            let overridden = (start..start + count).all(|i| lost.contains(&(5, u32::MAX, d.important, i)));
            MatchedDecl { name: d.name.to_string(), value: serialize(trim(&d.value)), important: d.important, overridden }
        }).collect();
        let rules = order.into_iter().filter_map(|(ctx, id)| {
            let (engine, set) = match ctx {
                0 => (Some(self), &self.rules),
                1 => (None, hints?),
                2 => (host, &host?.rules),
                3 => (slot, &slot?.rules),
                crate::cascade_match::PRES_HINT_CONTEXT => (None, &self.pres_hints),
                k => {
                    let engine = shadow.parts.get(k.checked_sub(crate::cascade_match::PART_CONTEXT)?)?.engine;
                    (Some(engine), &engine.rules)
                }
            };
            let rule = set.rules.get(id as usize)?;
            let decl = |important: bool, (index, p): (usize, &Prepared)| MatchedDecl {
                name: prepared_name(p),
                value: p.serialize_value(),
                important,
                overridden: lost.contains(&(ctx, id, important, index)),
            };
            let normal = rule.block.normal.iter().enumerate().map(|d| decl(false, d));
            let important = rule.block.important.iter().enumerate().map(|d| decl(true, d));
            let specificity = rule.selector.specificity;
            Some(MatchedRuleInfo {
                selector: Self::format_selector(&rule.selector),
                specificity: (specificity.0, specificity.1, specificity.2),
                origin: engine.map_or(RuleOriginKind::PresentationalHint, |e| e.rule_origin(rule.sheet_source_idx)),
                media_text: engine.and_then(|e| e.media_texts.get((rule.media as usize).wrapping_sub(1)).cloned()),
                layer_name: engine.and_then(|e| e.layer_names.get(rule.layer as usize).filter(|n| !n.is_empty()).cloned()),
                declarations: normal.chain(important).collect(),
            })
        }).collect();
        (inline_decls, rules)
    }

    fn rule_origin(&self, sheet: u32) -> RuleOriginKind {
        self.sheet_sources.get(sheet as usize).cloned().unwrap_or(RuleOriginKind::UserAgent)
    }

    /// The `top_k` rules whose selectors were evaluated most: by `full_checks`, then by the
    /// evaluations that did not match, then by `candidates`, then by rule order. Rules that were
    /// never a candidate are left out. O(rules log rules).
    pub fn summarize_hot_selectors(&self, profile: &SelectorProfile, top_k: usize) -> Vec<HotSelectorStat> {
        let rules = &self.rules.rules;
        let mut hot: Vec<(usize, SelectorProfSlot)> = profile.slots.iter().copied().enumerate()
            .filter(|(i, slot)| *i < rules.len() && slot.candidates != 0)
            .collect();
        hot.sort_by_key(|&(i, s)| {
            (Reverse(s.full_checks), Reverse(s.full_checks.saturating_sub(s.matches)), Reverse(s.candidates), i)
        });
        hot.truncate(top_k);
        hot.into_iter().map(|(i, slot)| HotSelectorStat {
            selector: Self::format_selector(&rules[i].selector),
            source: self.rule_origin(rules[i].sheet_source_idx).label(),
            candidates: slot.candidates,
            bloom_rejected: slot.bloom_rejected,
            full_checks: slot.full_checks,
            matches: slot.matches,
        }).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selector::{parse_selector_str, PseudoState};
    use crate::{parse_inline_style, parse_stylesheet};

    /// `(tag, id, class, parent)` rows; children of one parent are siblings in row order.
    type Row = (&'static str, &'static str, &'static str, Option<usize>);
    #[derive(Clone, Copy)]
    struct El<'a>(&'a [Row], usize);

    impl<'a> El<'a> {
        fn sibling(self, forward: bool) -> Option<Self> {
            let parent = self.0[self.1].3;
            let same = |i: &usize| self.0[*i].3 == parent;
            if forward { (self.1 + 1..self.0.len()).find(same) } else { (0..self.1).rev().find(same) }.map(|i| El(self.0, i))
        }
    }

    impl<'a> SelectorElement for El<'a> {
        fn local_name(&self) -> &str { self.0[self.1].0 }
        fn id(&self) -> Option<&str> { Some(self.0[self.1].1).filter(|id| !id.is_empty()) }
        fn has_class(self, class: &str) -> bool { self.0[self.1].2.split(' ').any(|c| c == class) }
        fn attr(&self, name: &str) -> Option<&str> {
            let (_, id, class, _) = self.0[self.1];
            match name {
                "class" => Some(class).filter(|c| !c.is_empty()),
                "id" => Some(id).filter(|i| !i.is_empty()),
                _ => None,
            }
        }
        fn parent_element(self) -> Option<Self> { self.0[self.1].3.map(|p| El(self.0, p)) }
        fn prev_element_sibling(self) -> Option<Self> { self.sibling(false) }
        fn next_element_sibling(self) -> Option<Self> { self.sibling(true) }
        fn first_element_child(self) -> Option<Self> { (0..self.0.len()).find(|&i| self.0[i].3 == Some(self.1)).map(|i| El(self.0, i)) }
        fn is_empty(self) -> bool { self.first_element_child().is_none() }
        fn is_root(self) -> bool { self.0[self.1].3.is_none() }
        fn pseudo_state(self) -> PseudoState { PseudoState::default() }
    }

    #[test]
    fn format_complex_selector_roundtrips_combinators_and_pseudos() {
        for text in [
            "div > .card + p:hover::before",
            ".tag-*.item--*:has(> .child-*)",
            "ul li ~ li:nth-child(2n+1):not(.x, #y)",
            "a[href^=\"http\" i]:nth-last-child(-n+3 of .row)",
            ":is(h1, h2) > span:first-child::first-line",
            "section:has(> img, + p) *",
            "nav:has(:is(:link, :visited, :any-link))",
            "input[type=\"checkbox\"]:checked:focus-within",
        ] {
            let parsed = parse_selector_str(text).unwrap();
            let formatted = StyleEngine::format_selector(&parsed.selectors[0]);
            assert_eq!(formatted, text, "left-to-right source order");
            assert_eq!(parse_selector_str(&formatted).unwrap(), parsed, "formatted text parses back to the same selector: {text}");
        }
    }

    #[test]
    fn class_prefix_requires_an_exact_dash_run_and_a_suffix() {
        let tree: [Row; 3] = [("body", "", "", None), ("div", "", "x tag-one-two", Some(0)), ("p", "", "tag- tag--a", Some(0))];
        let prefix = parse_selector_str(".tag-*").unwrap();
        assert!(prefix.matches(El(&tree, 1)));
        assert!(!prefix.matches(El(&tree, 2)));
        assert!(parse_selector_str(".tag--*").unwrap().matches(El(&tree, 2)));
        assert!(parse_selector_str("body:has(> .tag-*)").unwrap().matches(El(&tree, 0)));
        assert!(!parse_selector_str(".TAG-*").unwrap().matches(El(&tree, 1)));
        assert!(parse_selector_str(".tag*").is_err());
        assert!(parse_selector_str(".tag-**").is_err());
        assert_eq!(crate::cssom::serialize_selector("*.tag-*.active", false), ".tag-*.active");
    }

    #[test]
    fn inspect_matched_rules_orders_by_specificity_and_marks_overridden() {
        let tree: [Row; 2] = [("body", "", "", None), ("div", "hero", "card", Some(0))];
        let mut engine = StyleEngine::new();
        engine.add_author_stylesheet(parse_stylesheet(
            "div { color: red; top: 0px; display: inline }
             .card { color: green; top: 1px; padding-left: 2px }
             #hero { color: blue; padding-left: 3px }
             p, div.card { margin-top: 2px !important; width: 20px !important }",
        ));
        let external = RuleOriginKind::ExternalStylesheet("https://example.test/a.css".into());
        engine.add_author_stylesheet_with_source(
            parse_stylesheet("@media (min-width: 100px) { @layer theme { div { left: 4px } } } @media print { div { left: 9px } }"),
            external.clone(),
        );
        let inline = parse_inline_style("margin-top: 9px !important; color: black; width: 10px; bogus-prop: 1");
        let (inline_decls, rules) = engine.inspect_matched_rules(
            El(&tree, 1), &inline, ViewportCtx::default(), None, ShadowStyleCtx::default(), ContainerScope::EMPTY,
        );
        let flags = |decls: &[MatchedDecl]| -> Vec<(String, bool, bool)> {
            decls.iter().map(|d| (d.name.clone(), d.important, d.overridden)).collect()
        };
        let row = |name: &str, important: bool, overridden: bool| (name.to_string(), important, overridden);
        // Inline `!important` wins; inline normal beats author normal; author `!important` beats inline normal.
        assert_eq!(
            flags(&inline_decls),
            [row("margin-top", true, false), row("color", false, false), row("width", false, true), row("bogus-prop", false, true)]
        );
        assert_eq!(inline_decls[0].value, "9px");

        let author: Vec<&MatchedRuleInfo> = rules.iter().filter(|r| r.origin != RuleOriginKind::UserAgent).collect();
        let selectors: Vec<&str> = author.iter().map(|r| r.selector.as_str()).collect();
        assert_eq!(selectors, ["div.card", "#hero", ".card", "div", "div"], "author !important, then #id > .class > tag, then the layered rule");
        assert_eq!(flags(&author[0].declarations), [row("margin-top", true, true), row("width", true, false)]);
        assert_eq!(flags(&author[1].declarations), [row("color", false, true), row("padding-left", false, false)]);
        assert_eq!(flags(&author[2].declarations), [row("color", false, true), row("top", false, false), row("padding-left", false, true)]);
        assert_eq!(flags(&author[3].declarations), [row("color", false, true), row("top", false, true), row("display", false, false)]);
        assert_eq!(author[3].declarations[2].value, "inline");
        assert_eq!((author[0].specificity, author[1].specificity, author[2].specificity), ((0, 1, 1), (1, 0, 0), (0, 1, 0)));
        assert_eq!(author[0].origin, RuleOriginKind::InlineStyleTag(0));
        let layered = author[4];
        assert_eq!(layered.origin, external);
        assert_eq!(layered.layer_name.as_deref(), Some("theme"));
        assert_eq!(layered.media_text.as_deref(), Some("(width >= 100px)"));
        assert_eq!(flags(&layered.declarations), [row("left", false, false)], "the print rule did not match");
        assert!(author[..4].iter().all(|r| r.media_text.is_none() && r.layer_name.is_none()));

        // User-agent rules come last, and the author `display` beats the user agent's.
        let first_ua = rules.iter().position(|r| r.origin == RuleOriginKind::UserAgent).expect("div has user-agent rules");
        assert!(rules[first_ua..].iter().all(|r| r.origin == RuleOriginKind::UserAgent), "user-agent rules are the weakest");
        assert_eq!(first_ua, author.len());
        let ua_display: Vec<&MatchedDecl> =
            rules[first_ua..].iter().flat_map(|r| &r.declarations).filter(|d| d.name == "display").collect();
        assert!(!ua_display.is_empty() && ua_display.iter().all(|d| d.overridden), "UA display loses: {ua_display:?}");
    }

    #[test]
    fn selector_profile_counts_candidates_bloom_rejects_and_hot_rank() {
        let tree: [Row; 3] = [("body", "", "", None), ("div", "", "a", Some(0)), ("span", "", "b", Some(1))];
        let span = El(&tree, 2);
        let mut engine = StyleEngine::new();
        let ua_rules = engine.rule_set().len();
        engine.add_author_stylesheet(parse_stylesheet(
            ".b { color: red } .zz .b { color: blue } .yy .b { color: teal } div span { color: green } p { color: black }",
        ));
        let slot = |profile: &SelectorProfile, rule: usize| profile.slots.get(ua_rules + rule).copied().unwrap_or_default();
        let counts = |candidates, bloom_rejected, full_checks, matches| SelectorProfSlot { candidates, bloom_rejected, full_checks, matches };
        let run = |engine: &StyleEngine, profile: Option<&mut SelectorProfile>| {
            engine.profile_selector_matching(span, ViewportCtx::default(), None, ShadowStyleCtx::default(), ContainerScope::EMPTY, profile)
        };

        // Unprofiled: nothing is written anywhere.
        let matched = run(&engine, None);
        engine.compute_style(span, None, &[], ViewportCtx::default());
        assert!(engine.selector_profile().is_none(), "no counters exist until the profiler is armed");

        let mut profile = SelectorProfile::default();
        assert_eq!(run(&engine, Some(&mut profile)), matched, "profiling does not change what matches");
        assert_eq!(slot(&profile, 0), counts(1, 0, 1, 1), ".b: its class bucket names the span and it matches");
        // The first selector that needs ancestors walks them itself; the next one is filtered.
        assert_eq!(slot(&profile, 1), counts(1, 0, 1, 0), ".zz .b: evaluated, no match");
        assert_eq!(slot(&profile, 2), counts(1, 1, 0, 0), ".yy .b: the ancestor filter rejects it unevaluated");
        assert_eq!(slot(&profile, 3), counts(1, 0, 1, 1), "div span");
        assert_eq!(slot(&profile, 4), counts(0, 0, 0, 0), "p: never a candidate for a span");
        run(&engine, Some(&mut profile));
        assert_eq!(slot(&profile, 1), counts(2, 0, 2, 0), "counts add up over elements");

        // Armed, the real cascade counts the same events.
        engine.set_selector_profiling(true);
        engine.compute_style(span, None, &[], ViewportCtx::default());
        engine.compute_style(span, None, &[], ViewportCtx::default());
        let live = engine.selector_profile().expect("armed");
        assert_eq!((0..5).map(|r| slot(&live, r)).collect::<Vec<_>>(), (0..5).map(|r| slot(&profile, r)).collect::<Vec<_>>());
        engine.set_selector_profiling(false);
        assert!(engine.selector_profile().is_none());

        let hot = engine.summarize_hot_selectors(&profile, 3);
        assert_eq!(hot, engine.summarize_hot_selectors(&profile, 3), "ranking is deterministic");
        assert_eq!(hot.len(), 3);
        assert_eq!((hot[0].selector.as_str(), hot[0].full_checks, hot[0].matches), (".zz .b", 2, 0), "most wasted evaluations first");
        assert_eq!(hot[0].source, "<style> #0");
        assert!(hot.windows(2).all(|w| w[0].full_checks >= w[1].full_checks));
        assert!(engine.summarize_hot_selectors(&profile, 64).iter().all(|h| h.selector != "p" && h.candidates > 0));
    }
}
