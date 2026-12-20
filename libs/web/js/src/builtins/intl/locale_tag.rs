//! UTS 35 Unicode BCP 47 Locale Identifier parsing, validation, canonicalization,
//! `CanonicalizeLocaleList`, `ResolveLocale`, `SupportedLocales`, and Likely Subtags.

use super::bcp47_data::{
    lookup_pair, lookup_triple, COMPLEX_LANGUAGE_MAPPINGS, COMPLEX_REGION_MAPPINGS,
    GRANDFATHERED_TAG_ALIASES, LANGUAGE_MAPPINGS, LIKELY_SUBTAGS, REGION_MAPPINGS,
    SGN_REGION_ALIASES, TRANSFORM_MAPPINGS, UNICODE_MAPPINGS, VARIANT_MAPPINGS,
};
use super::data::AVAILABLE_LOCALES;
use super::IntlData;
use crate::error::JsResult;
use crate::object::ObjectKind;
use crate::value::JsValue;
use crate::vm::JsContext;
use std::collections::HashSet;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ParsedLocale {
    pub language: String,
    pub script: Option<String>,
    pub region: Option<String>,
    pub variants: Vec<String>,
    /// `-u-` attributes (sorted, deduplicated in canonical form).
    pub u_attrs: Vec<String>,
    /// `-u-` keywords `(key, value)` where `value == ""` means valueless / `"true"`.
    pub u_keywords: Vec<(String, String)>,
    /// `-t-` source language (canonicalized, lowercased).
    pub t_lang: Option<String>,
    /// `-t-` fields `(tkey, tvalue)`.
    pub t_fields: Vec<(String, String)>,
    /// Other singleton extensions `(singleton_byte, subtags)` excluding `u`, `t`, `x`.
    pub other_exts: Vec<(u8, Vec<String>)>,
    /// `-x-` private use subtags.
    pub private_use: Vec<String>,
}

#[inline]
pub(crate) fn is_alpha(s: &str, lo: usize, hi: usize) -> bool {
    (lo..=hi).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphabetic())
}

#[inline]
pub(crate) fn is_alnum(s: &str, lo: usize, hi: usize) -> bool {
    (lo..=hi).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

#[inline]
pub(crate) fn is_digits(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_digit())
}

#[inline]
pub(crate) fn is_language_subtag(s: &str) -> bool {
    is_alpha(s, 2, 3) || is_alpha(s, 5, 8)
}

#[inline]
pub(crate) fn is_script_subtag(s: &str) -> bool {
    is_alpha(s, 4, 4)
}

#[inline]
pub(crate) fn is_region_subtag(s: &str) -> bool {
    is_alpha(s, 2, 2) || is_digits(s, 3)
}

#[inline]
pub(crate) fn is_variant_subtag(s: &str) -> bool {
    is_alnum(s, 5, 8) || (is_alnum(s, 4, 4) && s.as_bytes()[0].is_ascii_digit())
}

#[inline]
fn is_u_key(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 2 && b[0].is_ascii_alphanumeric() && b[1].is_ascii_alphabetic()
}

#[inline]
fn is_t_key(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 2 && b[0].is_ascii_alphabetic() && b[1].is_ascii_digit()
}

/// Validates a Unicode `type` nonterminal (`alphanum{3,8} ("-" alphanum{3,8})*`).
pub(crate) fn is_valid_unicode_type(s: &str) -> bool {
    !s.is_empty() && s.split('-').all(|sub| is_alnum(sub, 3, 8))
}

/// Validates `-`-separated variant subtags (non-empty, each valid, no case-insensitive duplicates).
pub(crate) fn parse_variants_str(s: &str) -> Option<Vec<String>> {
    if s.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for part in s.split('-') {
        if !is_variant_subtag(part) {
            return None;
        }
        let low = part.to_ascii_lowercase();
        if out.contains(&low) {
            return None;
        }
        out.push(low);
    }
    Some(out)
}

/// Parses a UTS 35 `unicode_language_id` (language, optional script, optional region, variants).
/// Rejects duplicate variants.
fn parse_lang_id(parts: &[&str]) -> Option<(String, Option<String>, Option<String>, Vec<String>, usize)> {
    let first = *parts.first()?;
    if !is_language_subtag(first) {
        return None;
    }
    let language = first.to_ascii_lowercase();
    let mut i = 1;
    let mut script = None;
    if let Some(&s) = parts.get(i) {
        if is_script_subtag(s) {
            let mut sc = s.to_ascii_lowercase();
            sc.replace_range(0..1, &s[..1].to_ascii_uppercase());
            script = Some(sc);
            i += 1;
        }
    }
    let mut region = None;
    if let Some(&r) = parts.get(i) {
        if is_region_subtag(r) {
            region = Some(r.to_ascii_uppercase());
            i += 1;
        }
    }
    let mut variants = Vec::new();
    while let Some(&v) = parts.get(i) {
        if !is_variant_subtag(v) {
            break;
        }
        let low = v.to_ascii_lowercase();
        if variants.contains(&low) {
            return None;
        }
        variants.push(low);
        i += 1;
    }
    Some((language, script, region, variants, i))
}

impl ParsedLocale {
    /// Strict UTS 35 `unicode_locale_id` parser (ECMA-402 `IsStructurallyValidLanguageTag`).
    pub(crate) fn parse(tag: &str) -> Option<Self> {
        if tag.is_empty() || !tag.is_ascii() {
            return None;
        }
        let parts: Vec<&str> = tag.split('-').collect();
        if parts.iter().any(|p| p.is_empty()) {
            return None;
        }
        let (language, script, region, variants, mut i) = parse_lang_id(&parts)?;
        let mut seen_singletons: Vec<u8> = Vec::new();
        let mut u_attrs = Vec::new();
        let mut u_keywords = Vec::new();
        let mut t_lang = None;
        let mut t_fields = Vec::new();
        let mut other_exts = Vec::new();
        let mut private_use = Vec::new();

        while i < parts.len() {
            let s = parts[i];
            if s.len() != 1 || !s.as_bytes()[0].is_ascii_alphanumeric() {
                return None;
            }
            let singleton = s.as_bytes()[0].to_ascii_lowercase();
            i += 1;
            if singleton == b'x' {
                if i >= parts.len() {
                    return None;
                }
                while i < parts.len() {
                    if !is_alnum(parts[i], 1, 8) {
                        return None;
                    }
                    private_use.push(parts[i].to_ascii_lowercase());
                    i += 1;
                }
                break;
            }
            if seen_singletons.contains(&singleton) {
                return None;
            }
            seen_singletons.push(singleton);
            let start = i;
            while i < parts.len() && parts[i].len() != 1 {
                i += 1;
            }
            let body = &parts[start..i];
            if body.is_empty() {
                return None;
            }
            match singleton {
                b'u' => {
                    let mut j = 0;
                    while j < body.len() && is_alnum(body[j], 3, 8) {
                        u_attrs.push(body[j].to_ascii_lowercase());
                        j += 1;
                    }
                    while j < body.len() {
                        if !is_u_key(body[j]) {
                            return None;
                        }
                        let key = body[j].to_ascii_lowercase();
                        j += 1;
                        let val_start = j;
                        while j < body.len() && is_alnum(body[j], 3, 8) {
                            j += 1;
                        }
                        let val = body[val_start..j]
                            .iter()
                            .map(|p| p.to_ascii_lowercase())
                            .collect::<Vec<_>>()
                            .join("-");
                        u_keywords.push((key, val));
                    }
                    if u_attrs.is_empty() && u_keywords.is_empty() {
                        return None;
                    }
                }
                b't' => {
                    let mut j = 0;
                    // Optional tlang before first tkey
                    let first_tkey = body.iter().position(|p| is_t_key(p)).unwrap_or(body.len());
                    if first_tkey > 0 {
                        let (tl, ts, tr, tv, consumed) = parse_lang_id(&body[..first_tkey])?;
                        if consumed != first_tkey {
                            return None;
                        }
                        let mut sub = ParsedLocale {
                            language: tl,
                            script: ts,
                            region: tr,
                            variants: tv,
                            u_attrs: Vec::new(),
                            u_keywords: Vec::new(),
                            t_lang: None,
                            t_fields: Vec::new(),
                            other_exts: Vec::new(),
                            private_use: Vec::new(),
                        };
                        sub.canonicalize_lang_id();
                        t_lang = Some(sub.base_name().to_ascii_lowercase());
                        j = first_tkey;
                    }
                    let mut seen_tkeys: Vec<String> = Vec::new();
                    while j < body.len() {
                        if !is_t_key(body[j]) {
                            return None;
                        }
                        let key = body[j].to_ascii_lowercase();
                        if seen_tkeys.contains(&key) {
                            return None;
                        }
                        seen_tkeys.push(key.clone());
                        j += 1;
                        let vstart = j;
                        while j < body.len() && is_alnum(body[j], 3, 8) {
                            j += 1;
                        }
                        if j == vstart {
                            return None;
                        }
                        let val = body[vstart..j]
                            .iter()
                            .map(|p| p.to_ascii_lowercase())
                            .collect::<Vec<_>>()
                            .join("-");
                        t_fields.push((key, val));
                    }
                    if t_lang.is_none() && t_fields.is_empty() {
                        return None;
                    }
                }
                _ => {
                    let mut subs = Vec::with_capacity(body.len());
                    for &sub in body {
                        if !is_alnum(sub, 2, 8) {
                            return None;
                        }
                        subs.push(sub.to_ascii_lowercase());
                    }
                    other_exts.push((singleton, subs));
                }
            }
        }

        Some(ParsedLocale {
            language,
            script,
            region,
            variants,
            u_attrs,
            u_keywords,
            t_lang,
            t_fields,
            other_exts,
            private_use,
        })
    }

    /// Applies UTS 35 §3.2.1 alias replacement and sorting to the language/script/region/variants part.
    pub(crate) fn canonicalize_lang_id(&mut self) {
        // 1. Regular grandfathered (language, variant) pairs (`art-lojban`, `zh-guoyu`, etc.)
        if self.script.is_none() && self.region.is_none() {
            for &(glang, gvar, repl) in GRANDFATHERED_TAG_ALIASES {
                if self.language == glang {
                    if let Some(pos) = self.variants.iter().position(|v| v == gvar) {
                        self.language = repl.to_string();
                        self.variants.remove(pos);
                        break;
                    }
                }
            }
        }
        // 1b. Sign language `sgn-<REGION>` aliases (`sgn-GR` -> `gss`, etc.)
        if self.language == "sgn" && self.script.is_none() {
            if let Some(ref reg) = self.region {
                if let Some(repl) = lookup_pair(SGN_REGION_ALIASES, reg) {
                    self.language = repl.to_string();
                    self.region = None;
                }
            }
        }
        // 2. Language aliases (simple & complex)
        if let Some(repl) = lookup_pair(LANGUAGE_MAPPINGS, &self.language) {
            self.language = repl.to_string();
        } else if let Some(&(_, rlang, rscr, rreg)) =
            COMPLEX_LANGUAGE_MAPPINGS.iter().find(|&&(k, _, _, _)| k == self.language)
        {
            self.language = rlang.to_string();
            if self.script.is_none() && !rscr.is_empty() {
                self.script = Some(rscr.to_string());
            }
            if self.region.is_none() && !rreg.is_empty() {
                self.region = Some(rreg.to_string());
            }
        }
        // 3. Region aliases (simple & complex)
        if let Some(ref reg) = self.region.clone() {
            if let Some(repl) = lookup_pair(REGION_MAPPINGS, reg) {
                self.region = Some(repl.to_string());
            } else {
                let mut found = None;
                if let Some(ref sc) = self.script {
                    let key = format!("{}-{sc}", self.language);
                    found = lookup_triple(COMPLEX_REGION_MAPPINGS, reg, &key);
                }
                if found.is_none() {
                    found = lookup_triple(COMPLEX_REGION_MAPPINGS, reg, &self.language);
                }
                if found.is_none() {
                    found = lookup_triple(COMPLEX_REGION_MAPPINGS, reg, "default");
                }
                if let Some(repl) = found {
                    self.region = Some(repl.to_string());
                }
            }
        }
        // 4. Variant aliases (`hepburn-heploc` -> `alalc97`, `hy-arevela` -> `hy`, etc.)
        let has_heploc = self.variants.iter().any(|v| v == "heploc");
        if has_heploc {
            self.variants.retain(|v| v != "hepburn");
        }
        let old_vars = std::mem::take(&mut self.variants);
        for v in old_vars {
            if let Some(&(_, kind, repl)) = VARIANT_MAPPINGS.iter().find(|&&(k, _, _)| k == v) {
                match kind {
                    b'L' => self.language = repl.to_string(),
                    b'R' => self.region = Some(repl.to_string()),
                    _ => self.variants.push(repl.to_string()),
                }
            } else {
                self.variants.push(v);
            }
        }
        self.variants.sort();
        self.variants.dedup();
    }

    /// Full UTS 35 §3.2.1 canonicalization.
    pub(crate) fn canonicalize(&mut self) {
        self.canonicalize_lang_id();

        // Canonicalize `-u-` attributes & keywords (keep first occurrence of duplicate keys)
        self.u_attrs.sort();
        self.u_attrs.dedup();
        let mut dedup_kw: Vec<(String, String)> = Vec::with_capacity(self.u_keywords.len());
        for (k, v) in std::mem::take(&mut self.u_keywords) {
            if dedup_kw.iter().any(|(ek, _)| ek == &k) {
                continue;
            }
            let mapped = if let Some(repl) = lookup_triple(UNICODE_MAPPINGS, &k, &v) {
                repl.to_string()
            } else if k == "ca" && v == "islamicc" {
                "islamic-civil".to_string()
            } else if k == "ca" && v == "ethiopic-amete-alem" {
                "ethioaa".to_string()
            } else if matches!(k.as_str(), "kb" | "kc" | "kh" | "kk" | "kn") && v == "yes" {
                "true".to_string()
            } else if k == "kf" && v == "no" {
                "false".to_string()
            } else if k == "rg" || k == "sd" {
                // Canonicalize subdivision alias if present
                lookup_triple(UNICODE_MAPPINGS, &k, &v).unwrap_or(&v).to_string()
            } else {
                v
            };
            let final_v = if mapped == "true" { String::new() } else { mapped };
            dedup_kw.push((k, final_v));
        }
        dedup_kw.sort_by(|a, b| a.0.cmp(&b.0));
        self.u_keywords = dedup_kw;

        // Canonicalize `-t-` fields
        for (k, v) in &mut self.t_fields {
            if let Some(&(_, _, repl)) =
                TRANSFORM_MAPPINGS.iter().find(|&&(tk, tv, _)| tk == k && tv == v)
            {
                *v = repl.to_string();
            }
        }
        self.t_fields.sort_by(|a, b| a.0.cmp(&b.0));

        // Sort other extensions by singleton
        self.other_exts.sort_by_key(|(s, _)| *s);
    }

    pub(crate) fn base_name(&self) -> String {
        let mut out = self.language.clone();
        if let Some(ref sc) = self.script {
            out.push('-');
            out.push_str(sc);
        }
        if let Some(ref rg) = self.region {
            out.push('-');
            out.push_str(rg);
        }
        for v in &self.variants {
            out.push('-');
            out.push_str(v);
        }
        out
    }

    pub(crate) fn u_keyword(&self, key: &str) -> Option<&str> {
        self.u_keywords.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    pub(crate) fn set_u_keyword(&mut self, key: &str, value: String) {
        let val = if value == "true" { String::new() } else { value };
        if let Some(entry) = self.u_keywords.iter_mut().find(|(k, _)| k == key) {
            entry.1 = val;
        } else {
            self.u_keywords.push((key.to_string(), val));
            self.u_keywords.sort_by(|a, b| a.0.cmp(&b.0));
        }
    }

    pub(crate) fn format_tag(&self) -> String {
        let mut out = self.base_name();
        let mut exts: Vec<(u8, String)> = Vec::new();
        for (s, subs) in &self.other_exts {
            let mut s_str = String::new();
            s_str.push(*s as char);
            for sub in subs {
                s_str.push('-');
                s_str.push_str(sub);
            }
            exts.push((*s, s_str));
        }
        if self.t_lang.is_some() || !self.t_fields.is_empty() {
            let mut s_str = String::from("t");
            if let Some(ref tl) = self.t_lang {
                s_str.push('-');
                s_str.push_str(tl);
            }
            for (k, v) in &self.t_fields {
                s_str.push('-');
                s_str.push_str(k);
                s_str.push('-');
                s_str.push_str(v);
            }
            exts.push((b't', s_str));
        }
        if !self.u_attrs.is_empty() || !self.u_keywords.is_empty() {
            let mut s_str = String::from("u");
            for a in &self.u_attrs {
                s_str.push('-');
                s_str.push_str(a);
            }
            for (k, v) in &self.u_keywords {
                s_str.push('-');
                s_str.push_str(k);
                if !v.is_empty() && v != "true" {
                    s_str.push('-');
                    s_str.push_str(v);
                }
            }
            exts.push((b'u', s_str));
        }
        exts.sort_by_key(|(s, _)| *s);
        for (_, e) in exts {
            out.push('-');
            out.push_str(&e);
        }
        if !self.private_use.is_empty() {
            out.push_str("-x");
            for p in &self.private_use {
                out.push('-');
                out.push_str(p);
            }
        }
        out
    }

    /// UTS 35 `AddLikelySubtags` (`Intl.Locale.prototype.maximize`).
    pub(crate) fn maximize(&self) -> Self {
        let mut out = self.clone();
        let (l, s, r) = add_likely_subtags(
            &self.language,
            self.script.as_deref(),
            self.region.as_deref(),
        );
        out.language = l;
        out.script = s;
        out.region = r;
        out
    }

    /// UTS 35 `RemoveLikelySubtags` (`Intl.Locale.prototype.minimize`).
    pub(crate) fn minimize(&self) -> Self {
        let max = self.maximize();
        let ml = &max.language;
        let ms = max.script.as_deref();
        let mr = max.region.as_deref();
        let mut out = self.clone();
        // 1. Try language only
        let t1 = add_likely_subtags(ml, None, None);
        if t1.0 == *ml && t1.1.as_deref() == ms && t1.2.as_deref() == mr {
            out.language = ml.clone();
            out.script = None;
            out.region = None;
            return out;
        }
        // 2. Try language + region
        if let Some(mr_s) = mr {
            let t2 = add_likely_subtags(ml, None, Some(mr_s));
            if t2.0 == *ml && t2.1.as_deref() == ms && t2.2.as_deref() == mr {
                out.language = ml.clone();
                out.script = None;
                out.region = Some(mr_s.to_string());
                return out;
            }
        }
        // 3. Try language + script
        if let Some(ms_s) = ms {
            let t3 = add_likely_subtags(ml, Some(ms_s), None);
            if t3.0 == *ml && t3.1.as_deref() == ms && t3.2.as_deref() == mr {
                out.language = ml.clone();
                out.script = Some(ms_s.to_string());
                out.region = None;
                return out;
            }
        }
        max
    }
}

fn split_lsr(tag: &str) -> (String, String, String) {
    let mut parts = tag.split('-');
    let l = parts.next().unwrap_or("en").to_string();
    let s = parts.next().unwrap_or("Latn").to_string();
    let r = parts.next().unwrap_or("US").to_string();
    (l, s, r)
}

/// CLDR 44+ AddLikelySubtags algorithm. Unknown languages with no likely-subtag
/// match keep missing subtags as `None` (no fabricated `Latn-001`).
pub(crate) fn add_likely_subtags(
    lang: &str,
    script: Option<&str>,
    region: Option<&str>,
) -> (String, Option<String>, Option<String>) {
    if lang != "und" && script.is_some() && region.is_some() {
        return (lang.to_string(), script.map(str::to_string), region.map(str::to_string));
    }
    let lookup = |k: &str| lookup_pair(LIKELY_SUBTAGS, k).map(split_lsr);
    let fill = |base: (String, String, String)| {
        let l = if lang == "und" { base.0 } else { lang.to_string() };
        let s = Some(script.map_or(base.1, str::to_string));
        let r = Some(region.map_or(base.2, str::to_string));
        (l, s, r)
    };
    if let (Some(sc), Some(rg)) = (script, region) {
        if let Some(m) = lookup(&format!("{lang}-{sc}-{rg}")) {
            return fill(m);
        }
    }
    if let Some(sc) = script {
        if let Some(m) = lookup(&format!("{lang}-{sc}")) {
            return fill(m);
        }
    }
    if let Some(rg) = region {
        if let Some(m) = lookup(&format!("{lang}-{rg}")) {
            return fill(m);
        }
    }
    if lang != "und" {
        if let Some(m) = lookup(lang) {
            return fill(m);
        }
        // Unknown primary language: only fill if script or region alone resolves via `und-*`,
        // otherwise keep missing subtags absent!
        if let Some(sc) = script {
            if let Some(m) = lookup(&format!("und-{sc}")) {
                return (lang.to_string(), Some(sc.to_string()), Some(region.map_or(m.2, str::to_string)));
            }
        }
        if let Some(rg) = region {
            if let Some(m) = lookup(&format!("und-{rg}")) {
                return (lang.to_string(), Some(script.map_or(m.1, str::to_string)), Some(rg.to_string()));
            }
        }
        return (lang.to_string(), script.map(str::to_string), region.map(str::to_string));
    }
    if let Some(sc) = script {
        if let Some(m) = lookup(&format!("und-{sc}")) {
            return fill(m);
        }
    }
    if let Some(rg) = region {
        if let Some(m) = lookup(&format!("und-{rg}")) {
            return fill(m);
        }
    }
    fill(lookup("und").unwrap_or_else(|| ("en".to_string(), "Latn".to_string(), "US".to_string())))
}

/// Validates and canonicalizes a BCP 47 / UTS 35 locale identifier.
pub(crate) fn canonical_tag(tag: &str) -> Option<String> {
    let mut parsed = ParsedLocale::parse(tag)?;
    parsed.canonicalize();
    Some(parsed.format_tag())
}

/// Strips `-u-`, `-t-`, other extensions, and `-x-` from a canonical tag.
pub(crate) fn base_name_of(canonical: &str) -> &str {
    for (idx, part) in canonical.match_indices('-') {
        let rest = &canonical[idx + 1..];
        let next_len = rest.find('-').unwrap_or(rest.len());
        if next_len == 1 {
            return &canonical[..idx];
        }
        let _ = part;
    }
    canonical
}

/// Extracts `[[Locale]]` directly if `v` is an `Intl.Locale` instance.
pub(crate) fn intl_locale_tag(cx: &JsContext<'_>, v: JsValue) -> Option<String> {
    let id = v.as_obj()?;
    if let ObjectKind::Intl(obj) = &cx.vm.heap.obj(id).kind {
        if let IntlData::Locale(ref loc) = obj.data {
            return Some(loc.tag.clone());
        }
    }
    None
}

/// ECMA-402 §9.2.1 `CanonicalizeLocaleList(locales)`:
/// Supports `undefined`, `Intl.Locale`, strings, and array-likes with exact `HasProperty` checks.
pub(crate) fn locale_list(cx: &mut JsContext<'_>, v: JsValue) -> JsResult<Vec<String>> {
    if v.is_undefined() {
        return Ok(Vec::new());
    }
    if let Some(tag) = intl_locale_tag(cx, v) {
        return Ok(vec![tag]);
    }
    if v.is_string() {
        let text = cx.to_string(v)?;
        let Some(tag) = canonical_tag(&text) else {
            let shown: String = text.chars().take(32).collect();
            return Err(cx.vm.range_error(&format!("Invalid language tag: {shown}")));
        };
        return Ok(vec![tag]);
    }
    let obj = cx.to_object(v)?;
    let obj_val = JsValue::from_obj(obj);
    cx.root(obj_val);
    let len = cx.length_of(obj_val)?;
    let mut tags = Vec::new();
    let mut seen = HashSet::new();
    for k in 0..len {
        cx.vm.tick()?;
        let k_str = k.to_string();
        let pk = cx.vm.atoms.intern(&k_str);
        if !cx.mop_has(obj, pk)? {
            continue;
        }
        let item = cx.get_prop(obj, pk, obj_val)?;
        if !item.is_string() && !item.is_object() {
            return Err(cx.vm.type_error("A locale must be a string or an object"));
        }
        let tag = if let Some(loc_tag) = intl_locale_tag(cx, item) {
            loc_tag
        } else {
            let text = cx.to_string(item)?;
            let Some(tag) = canonical_tag(&text) else {
                let shown: String = text.chars().take(32).collect();
                return Err(cx.vm.range_error(&format!("Invalid language tag: {shown}")));
            };
            tag
        };
        if seen.insert(tag.clone()) {
            tags.push(tag);
        }
    }
    Ok(tags)
}

/// ECMA-402 `BestAvailableLocale(availableLocales, locale)` on base name (no extensions).
pub(crate) fn best_available_locale(candidate: &str) -> Option<&'static str> {
    let mut cur = base_name_of(candidate);
    loop {
        if let Ok(idx) = AVAILABLE_LOCALES.binary_search(&cur) {
            return Some(AVAILABLE_LOCALES[idx]);
        }
        let Some(pos) = cur.rfind('-') else {
            return None;
        };
        let mut next_pos = pos;
        if next_pos >= 2 && cur.as_bytes()[next_pos - 2] == b'-' {
            next_pos -= 2;
        }
        cur = &cur[..next_pos];
    }
}

/// Resolved locale record returned by `resolve_locale`.
#[derive(Clone, Debug)]
pub(crate) struct ResolvedLocale {
    /// Base matched locale (e.g. `"en-US"`, `"de-DE"`).
    pub data_locale: String,
    /// Full resolved `locale` string (including matched relevant `-u-` extension keys).
    pub locale: String,
    /// Matched relevant `-u-` keyword values requested in the tag (only for `relevant_keys`).
    ext: Vec<(&'static str, String)>,
}

impl ResolvedLocale {
    pub(super) fn extension(&self, key: &str) -> Option<&str> {
        self.ext.iter().find(|(k, _)| *k == key).map(|(_, v)| v.as_str())
    }

    pub(super) fn numbering_system(&self) -> String {
        self.extension("nu")
            .unwrap_or_else(|| super::number::default_numbering_system(&self.data_locale))
            .to_string()
    }
}

/// Keep extensions from the same requested tag as the selected data locale.
pub(super) fn match_requested<'a>(default: &'a str, requested: &[String]) -> (&'a str, Option<ParsedLocale>) {
    for tag in requested {
        if let Some(locale) = best_available_locale(tag) {
            return (locale, ParsedLocale::parse(tag));
        }
    }
    (default, None)
}

/// An explicit option takes priority. Include the keyword in `locale` only
/// if the requested tag supplied the final value.
pub(super) fn resolve_keyword<'a>(
    suffix: &mut String,
    key: &str,
    tagged: Option<&'a str>,
    option: Option<&'a str>,
) -> Option<&'a str> {
    let value = option.or(tagged)?;
    if tagged == Some(value) {
        if suffix.is_empty() {
            suffix.push_str("-u");
        }
        suffix.push('-');
        suffix.push_str(key);
        if value != "true" {
            suffix.push('-');
            suffix.push_str(value);
        }
    }
    Some(value)
}

/// ECMA-402 `ResolveLocale` with the VM's default from `AVAILABLE_LOCALES`.
/// `relevant_keys`: slice of `(u_key, override_opt, validator)`.
pub(crate) fn resolve_locale(
    default_locale: &str,
    requested: &[String],
    relevant_keys: &[(&'static str, Option<&str>, fn(&str) -> bool)],
) -> ResolvedLocale {
    let (matched_data, parsed) = match_requested(default_locale, requested);
    let mut resolved_ext = Vec::new();
    let mut suffix = String::new();
    for &(key, option, is_valid) in relevant_keys {
        let tagged = parsed.as_ref()
            .and_then(|p| p.u_keyword(key))
            .map(|v| if v.is_empty() { "true" } else { v })
            .filter(|v| is_valid(v));
        if let Some(value) = resolve_keyword(&mut suffix, key, tagged, option) {
            resolved_ext.push((key, value.to_owned()));
        }
    }
    let locale = matched_data.to_owned() + &suffix;
    ResolvedLocale { data_locale: matched_data.to_string(), locale, ext: resolved_ext }
}

/// `resolve_locale` for the services that format: they know Norwegian Bokmål without its region.
pub(crate) fn resolve_formatter_locale(
    default_locale: &str,
    requested: &[String],
    relevant_keys: &[(&'static str, Option<&str>, fn(&str) -> bool)],
) -> ResolvedLocale {
    let mut resolved = resolve_locale(default_locale, requested, relevant_keys);
    if resolved.data_locale == "nb-NO" {
        resolved.locale.replace_range(..resolved.data_locale.len(), "nb");
        resolved.data_locale.truncate(2);
    }
    resolved
}

/// `LookupSupportedLocales`: keeps requested tags whose base matches an available locale.
pub(crate) fn supported_locales(requested: &[String]) -> Vec<String> {
    requested
        .iter()
        .filter(|tag| best_available_locale(tag).is_some())
        .cloned()
        .collect()
}
