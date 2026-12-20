//! `Intl.DisplayNames` (ECMA-402 §12 / DisplayNames-v2):
//! `language`, `region`, `script`, `currency`, `calendar`, and `dateTimeField`.

use super::data::{canonical_calendar, SUPPORTED_CURRENCIES};
use super::locales;
use super::locale_tag::{
    canonical_tag, is_alpha, is_region_subtag, is_script_subtag, is_valid_unicode_type,
    resolve_formatter_locale,
};
use super::{get_option, record, this_data, IntlData, Props, DISPLAY_NAMES};
use crate::builtins::{arg, methods};
use crate::error::JsResult;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

#[derive(Clone)]
pub struct DisplayNames {
    pub locale: String,
    pub data_locale: String,
    pub style: &'static str,
    pub kind: &'static str,
    pub fallback: &'static str,
    pub language_display: &'static str,
}

pub(super) fn install(vm: &mut Vm, intl: ObjId) {
    let proto = super::install_ctor::<DISPLAY_NAMES>(vm, intl, 2);
    methods(vm, proto, &[("of", 1, of_method), ("resolvedOptions", 0, resolved_options)]);
    vm.define_tag(proto, "Intl.DisplayNames");
}

pub(super) fn options(cx: &mut JsContext<'_>, requested: &[String], o: Option<ObjId>) -> JsResult<DisplayNames> {
    let style = get_option(cx, o, "style", &["narrow", "short", "long"], Some("long"))?.unwrap();
    let kind = get_option(
        cx,
        o,
        "type",
        &["language", "region", "script", "currency", "calendar", "dateTimeField"],
        None,
    )?;
    let Some(kind) = kind else {
        return Err(cx.vm.type_error("Intl.DisplayNames requires a type option"));
    };
    let fallback = get_option(cx, o, "fallback", &["code", "none"], Some("code"))?.unwrap();
    let language_display =
        get_option(cx, o, "languageDisplay", &["dialect", "standard"], Some("dialect"))?.unwrap();

    let res = resolve_formatter_locale(cx.vm.default_locale, requested, &[]);
    Ok(DisplayNames {
        locale: res.locale,
        data_locale: res.data_locale,
        style,
        kind,
        fallback,
        language_display,
    })
}

fn resolved_options(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let IntlData::DisplayNames(dn) = this_data(cx, this, DISPLAY_NAMES)? else { unreachable!() };
    let mut props: Props = vec![
        ("locale", cx.vm.new_string(&dn.locale)),
        ("style", cx.vm.new_string(dn.style)),
        ("type", cx.vm.new_string(dn.kind)),
        ("fallback", cx.vm.new_string(dn.fallback)),
    ];
    if dn.kind == "language" {
        props.push(("languageDisplay", cx.vm.new_string(dn.language_display)));
    }
    Ok(record(cx.vm, &props))
}

fn of_method(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let IntlData::DisplayNames(dn) = this_data(cx, this, DISPLAY_NAMES)? else { unreachable!() };
    let code_str = cx.to_string(arg(args, 0))?.to_string();

    let (canon, looked_up): (String, Option<String>) = match dn.kind {
        "language" => {
            // CanonicalCodeForDisplayNames: must be a structurally valid Unicode language_id
            // (no extensions, no private use!).
            let Some(parsed) = super::locale_tag::ParsedLocale::parse(&code_str) else {
                return Err(cx.vm.range_error("Invalid language code"));
            };
            if !parsed.u_attrs.is_empty()
                || !parsed.u_keywords.is_empty()
                || parsed.t_lang.is_some()
                || !parsed.t_fields.is_empty()
                || !parsed.other_exts.is_empty()
                || !parsed.private_use.is_empty()
            {
                return Err(cx.vm.range_error("Language display code must not contain extensions"));
            }
            let c = canonical_tag(&code_str).unwrap_or(code_str);
            let name = dn.language(&c);
            (c, name)
        }
        "region" => {
            if !is_region_subtag(&code_str) {
                return Err(cx.vm.range_error("Invalid region code"));
            }
            let c = code_str.to_ascii_uppercase();
            let name = dn.name('r', &c).map(str::to_string);
            (c, name)
        }
        "script" => {
            if !is_script_subtag(&code_str) {
                return Err(cx.vm.range_error("Invalid script code"));
            }
            let mut c = code_str.to_ascii_lowercase();
            c.replace_range(0..1, &code_str[..1].to_ascii_uppercase());
            let name = dn.name('s', &c).map(str::to_string);
            (c, name)
        }
        "currency" => {
            if !is_alpha(&code_str, 3, 3) {
                return Err(cx.vm.range_error("Invalid currency code"));
            }
            let c = code_str.to_ascii_uppercase();
            let name = dn.currency(&c).map(str::to_string);
            (c, name)
        }
        "calendar" => {
            if !is_valid_unicode_type(&code_str) {
                return Err(cx.vm.range_error("Invalid calendar code"));
            }
            let c = code_str.to_ascii_lowercase();
            let mapped = canonical_calendar(&c).unwrap_or(&c);
            let name = dn.name('c', mapped).map(str::to_string);
            (c, name)
        }
        "dateTimeField" => {
            let Some(name) = dn.date_time_field(&code_str) else {
                return Err(cx.vm.range_error("Invalid dateTimeField code"));
            };
            (code_str, Some(name.to_string()))
        }
        _ => unreachable!(),
    };

    if let Some(name) = looked_up {
        return Ok(cx.vm.new_string(&name));
    }
    if dn.fallback == "code" {
        Ok(cx.vm.new_string(&canon))
    } else {
        Ok(JsValue::UNDEFINED)
    }
}

impl DisplayNames {
    /// The name of `key` in this style: the short one where the locale tells them apart.
    fn name(&self, kind: char, code: &str) -> Option<&'static str> {
        let tables = locales::find(&self.data_locale);
        let short = if self.style == "long" { None } else { tables.name(&format!("{kind}.s:{code}")) };
        short.or_else(|| tables.name(&format!("{kind}:{code}")))
    }

    /// The name of a script (`s`) or region (`r`) inside the parentheses after a language.
    fn name_within(&self, kind: char, code: &str) -> Option<String> {
        let tables = locales::find(&self.data_locale);
        let own = if self.style == "long" { None } else { tables.name(&format!("{kind}.s:{code}")) };
        let own = own.or_else(|| tables.name(&format!("{kind}c:{code}")));
        own.or_else(|| self.name(kind, code)).map(|name| name.replace(['(', '（'], "[").replace([')', '）'], "]"))
    }

    /// The name of a language tag. Without `fallback: "code"` every subtag must have one.
    fn language(&self, code: &str) -> Option<String> {
        let parsed = super::locale_tag::ParsedLocale::parse(code)?;
        let tables = locales::find(&self.data_locale);
        let code_as_name = |code: &str| (self.fallback == "code").then(|| code.to_string());
        let language = if parsed.language.is_empty() { "und" } else { &parsed.language };
        let (script, region) = (parsed.script.as_deref(), parsed.region.as_deref());
        // A dialect has a name of its own, such as British English.
        let dialect = match (script, region) {
            (Some(subtag), None) | (None, Some(subtag)) if self.language_display == "dialect" => {
                self.name('l', &format!("{language}-{subtag}"))
            }
            _ => None,
        };
        let mut details = Vec::new();
        if dialect.is_none() {
            if let Some(script) = script {
                details.push(self.name_within('s', script).or_else(|| code_as_name(script))?);
            }
            if let Some(region) = region {
                details.push(self.name_within('r', region).or_else(|| code_as_name(region))?);
            }
        }
        for variant in &parsed.variants {
            details.push(tables.name(&format!("v:{variant}")).map_or_else(|| variant.to_ascii_uppercase(), String::from));
        }
        let base = match dialect.or_else(|| self.name('l', language)) {
            Some(name) => name.to_string(),
            None if details.is_empty() => return None,
            None => code_as_name(language)?,
        };
        if details.is_empty() {
            return Some(base);
        }
        let mut inner = details[0].clone();
        for next in &details[1..] {
            inner = tables.name("ls").unwrap_or("{0}, {1}").replace("{0}", &inner).replace("{1}", next);
        }
        Some(tables.name("lp").unwrap_or("{0} ({1})").replace("{0}", &base).replace("{1}", &inner))
    }

    fn currency(&self, code: &str) -> Option<&'static str> {
        // Currencies out of use have names too, but `Intl.supportedValuesOf` does not list them.
        let listed = SUPPORTED_CURRENCIES.binary_search(&code);
        if listed.is_err() && self.fallback == "none" {
            return None;
        }
        let row = locales::find(&self.data_locale).currency(code);
        let name = row.and_then(|row| row.split('|').nth(2)).filter(|name| !name.is_empty());
        name.or_else(|| listed.ok().map(|at| SUPPORTED_CURRENCIES[at]))
    }

    fn date_time_field(&self, field: &str) -> Option<&'static str> {
        let names = locales::find(&self.data_locale).name(&format!("f:{field}"))?;
        let at = match self.style {
            "long" => 0,
            "short" => 1,
            _ => 2,
        };
        names.split('|').take(at + 1).last()
    }
}
