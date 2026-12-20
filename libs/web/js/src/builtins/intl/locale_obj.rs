//! `Intl.Locale` (ECMA-402 §14 + Locale Info Proposal Stage 3/4 + `variants` option).

use super::bcp47_data::{LTR_SCRIPTS, RTL_SCRIPTS};
use super::data::{
    default_calendars_for_region, default_hour_cycles, week_info_for_region,
};
use super::locale_tag::{
    best_available_locale, intl_locale_tag, is_language_subtag, is_region_subtag,
    is_script_subtag, is_valid_unicode_type, parse_variants_str, ParsedLocale,
};
use super::tz_rules::time_zones_for_region;
use super::{alloc_intl, get_option, option_value, options_object, record, strings, IntlData, LOCALE_KIND};
use crate::builtins::{arg, getter, methods};
use crate::error::JsResult;
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

#[derive(Clone, Debug)]
pub struct IntlLocale {
    pub tag: String,
    pub(crate) parsed: ParsedLocale,
}

impl IntlLocale {
    fn from_parsed(mut parsed: ParsedLocale) -> Self {
        parsed.canonicalize();
        Self { tag: parsed.format_tag(), parsed }
    }
}

pub(super) fn install(vm: &mut Vm, intl: ObjId) {
    let proto = super::install_ctor::<LOCALE_KIND>(vm, intl, 1);
    vm.define_tag(proto, "Intl.Locale");

    methods(
        vm,
        proto,
        &[
            ("maximize", 0, transform::<true>),
            ("minimize", 0, transform::<false>),
            ("toString", 0, to_string),
            ("getCalendars", 0, get_calendars),
            ("getCollations", 0, get_collations),
            ("getHourCycles", 0, get_hour_cycles),
            ("getNumberingSystems", 0, get_numbering_systems),
            ("getTextInfo", 0, get_text_info),
            ("getTimeZones", 0, get_time_zones),
            ("getWeekInfo", 0, get_week_info),
        ],
    );

    let getters: &[(&str, crate::vm::NativeCallback)] = &[
        ("baseName", get_base_name),
        ("calendar", |cx, t, _| text(cx, t, |l| l.u_keyword("ca"))),
        ("caseFirst", |cx, t, _| text(cx, t, |l| l.u_keyword("kf"))),
        ("collation", |cx, t, _| text(cx, t, |l| l.u_keyword("co"))),
        ("firstDayOfWeek", |cx, t, _| text(cx, t, |l| l.u_keyword("fw"))),
        ("hourCycle", |cx, t, _| text(cx, t, |l| l.u_keyword("hc"))),
        ("language", |cx, t, _| text(cx, t, |l| Some(&l.language))),
        ("numberingSystem", |cx, t, _| text(cx, t, |l| l.u_keyword("nu"))),
        ("numeric", get_numeric),
        ("region", |cx, t, _| text(cx, t, |l| l.region.as_deref())),
        ("script", |cx, t, _| text(cx, t, |l| l.script.as_deref())),
        ("variants", get_variants),
    ];
    for &(name, f) in getters {
        let k = vm.atoms.intern(name);
        getter(vm, proto, k, &format!("get {name}"), f);
    }
}

fn opt_string(cx: &mut JsContext<'_>, o: Option<ObjId>, name: &str) -> JsResult<Option<String>> {
    let v = option_value(cx, o, name)?;
    if v.is_undefined() {
        return Ok(None);
    }
    Ok(Some(cx.to_string(v)?.to_string()))
}

fn weekday_to_u_value(s: &str) -> &str {
    match s {
        "0" | "7" => "sun",
        "1" => "mon",
        "2" => "tue",
        "3" => "wed",
        "4" => "thu",
        "5" => "fri",
        "6" => "sat",
        other => other,
    }
}

fn unicode_option(
    cx: &mut JsContext<'_>, o: Option<ObjId>, parsed: &mut ParsedLocale, name: &str, key: &str,
) -> JsResult<()> {
    let Some(mut value) = opt_string(cx, o, name)? else { return Ok(()) };
    if key == "fw" {
        value = weekday_to_u_value(&value).to_string();
    }
    if !is_valid_unicode_type(&value) {
        return Err(cx.vm.range_error(&format!("Invalid {name} option")));
    }
    value.make_ascii_lowercase();
    parsed.set_u_keyword(key, value);
    Ok(())
}

pub(super) fn options(cx: &mut JsContext<'_>, args: &[JsValue]) -> JsResult<IntlLocale> {
    let tag_arg = arg(args, 0);
    if !tag_arg.is_string() && !tag_arg.is_object() {
        return Err(cx.vm.type_error("First argument to Intl.Locale must be a string or object"));
    }
    let tag_str = if let Some(t) = intl_locale_tag(cx, tag_arg) {
        t
    } else {
        cx.to_string(tag_arg)?.to_string()
    };

    let o = options_object(cx, arg(args, 1), false)?;
    let Some(mut parsed) = ParsedLocale::parse(&tag_str) else {
        return Err(cx.vm.range_error(&format!("Invalid language tag: {tag_str}")));
    };
    // Canonicalize once before applying language-id overrides (UpdateLanguageId).
    parsed.canonicalize();

    // UpdateLanguageId option order: language, script, region, variants
    if let Some(lang) = opt_string(cx, o, "language")? {
        if !is_language_subtag(&lang) {
            return Err(cx.vm.range_error("Invalid language option"));
        }
        parsed.language = lang.to_ascii_lowercase();
    }
    if let Some(script) = opt_string(cx, o, "script")? {
        if !is_script_subtag(&script) {
            return Err(cx.vm.range_error("Invalid script option"));
        }
        let mut sc = script.to_ascii_lowercase();
        sc.replace_range(0..1, &script[..1].to_ascii_uppercase());
        parsed.script = Some(sc);
    }
    if let Some(region) = opt_string(cx, o, "region")? {
        if !is_region_subtag(&region) {
            return Err(cx.vm.range_error("Invalid region option"));
        }
        parsed.region = Some(region.to_ascii_uppercase());
    }
    if let Some(variants) = opt_string(cx, o, "variants")? {
        let Some(vs) = parse_variants_str(&variants) else {
            return Err(cx.vm.range_error("Invalid variants option"));
        };
        parsed.variants = vs;
    }

    // Re-canonicalize base tag after language-id updates
    parsed.canonicalize();

    // Read and validate each extension before looking up the next option.
    unicode_option(cx, o, &mut parsed, "calendar", "ca")?;
    unicode_option(cx, o, &mut parsed, "collation", "co")?;
    unicode_option(cx, o, &mut parsed, "firstDayOfWeek", "fw")?;
    if let Some(hc) = get_option(cx, o, "hourCycle", &["h11", "h12", "h23", "h24"], None)? {
        parsed.set_u_keyword("hc", hc.to_string());
    }
    if let Some(kf) = get_option(cx, o, "caseFirst", &["upper", "lower", "false"], None)? {
        parsed.set_u_keyword("kf", kf.to_string());
    }
    let numeric = option_value(cx, o, "numeric")?;
    if !numeric.is_undefined() {
        parsed.set_u_keyword("kn", if cx.vm.truthy(numeric) { "true" } else { "false" }.to_string());
    }
    unicode_option(cx, o, &mut parsed, "numberingSystem", "nu")?;
    Ok(IntlLocale::from_parsed(parsed))
}

fn this_locale<'a>(cx: &'a mut JsContext, this: JsValue) -> JsResult<&'a IntlLocale> {
    let id = super::this_id(cx, this, LOCALE_KIND)?;
    let IntlData::Locale(loc) = super::intl_data(cx.vm, id) else { unreachable!() };
    Ok(loc)
}

fn transform<const MAXIMIZE: bool>(cx: &mut JsContext, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let parsed = &this_locale(cx, this)?.parsed;
    let adjusted = if MAXIMIZE { parsed.maximize() } else { parsed.minimize() };
    let proto = cx.vm.realm.intl_protos[LOCALE_KIND];
    let locale = IntlLocale::from_parsed(adjusted);
    Ok(JsValue::from_obj(alloc_intl(cx.vm, proto, IntlData::Locale(locale))))
}

fn to_string(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let tag = this_locale(cx, this)?.tag.as_str().into();
    Ok(cx.vm.new_string_rc(tag))
}

fn get_base_name(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let name = this_locale(cx, this)?.parsed.base_name();
    Ok(cx.vm.new_string(&name))
}

fn text(cx: &mut JsContext<'_>, this: JsValue, select: impl FnOnce(&ParsedLocale) -> Option<&str>) -> JsResult<JsValue> {
    let value = select(&this_locale(cx, this)?.parsed).map(std::rc::Rc::from);
    Ok(value.map_or(JsValue::UNDEFINED, |s| cx.vm.new_string_rc(s)))
}

fn get_numeric(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    Ok(JsValue::from_bool(matches!(loc.parsed.u_keyword("kn"), Some("" | "true"))))
}

fn get_variants(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    if loc.parsed.variants.is_empty() {
        Ok(JsValue::UNDEFINED)
    } else {
        let variants = loc.parsed.variants.join("-");
        Ok(cx.vm.new_string(&variants))
    }
}

/// Resolves effective region for Locale Info methods (`-u-rg-`, `-u-sd-`, explicit region, or likely subtags).
fn effective_region(loc: &IntlLocale) -> String {
    // 1. `-u-rg-` region override (e.g. `gbzzzz` -> `GB`, `150zzzz` -> `150`)
    if let Some(rg) = loc.parsed.u_keyword("rg") {
        if let Some(prefix) = rg.strip_suffix("zzzz") {
            if is_region_subtag(prefix) {
                return prefix.to_ascii_uppercase();
            }
        }
    }
    // 2. Explicit region subtag
    if let Some(ref r) = loc.parsed.region {
        return r.clone();
    }
    // 3. `-u-sd-` subdivision prefix (e.g. `gbeng` -> `GB`, `usca` -> `US`)
    if let Some(sd) = loc.parsed.u_keyword("sd") {
        if sd.len() >= 3 {
            let p2 = &sd[..2];
            if p2.bytes().all(|b| b.is_ascii_alphabetic()) {
                return p2.to_ascii_uppercase();
            }
        }
    }
    // 4. AddLikelySubtags region
    let max = loc.parsed.maximize();
    max.region.unwrap_or_else(|| "US".to_string())
}

fn get_calendars(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    if let Some(ca) = loc.parsed.u_keyword("ca").filter(|s| !s.is_empty()) {
        let ca = ca.to_owned();
        return Ok(strings(cx.vm, &[ca]));
    }
    let reg = effective_region(loc);
    Ok(strings(cx.vm, default_calendars_for_region(&reg)))
}

fn get_collations(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    if let Some(co) = loc.parsed.u_keyword("co") {
        let co = co.to_owned();
        return Ok(strings(cx.vm, &[co]));
    }
    let list: &[&str] = match loc.parsed.language.as_str() {
        "zh" => &["emoji", "eor", "pinyin", "stroke", "zhuyin"],
        "de" => &["emoji", "eor", "phonebk"],
        "es" => &["emoji", "eor", "trad"],
        "ko" => &["emoji", "eor", "searchjl"],
        _ => &["emoji", "eor"],
    };
    Ok(strings(cx.vm, list))
}

fn get_hour_cycles(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    if let Some(hc) = loc.parsed.u_keyword("hc").filter(|s| !s.is_empty()) {
        let hc = hc.to_owned();
        return Ok(strings(cx.vm, &[hc]));
    }
    let reg = effective_region(loc);
    let cycles = default_hour_cycles(&loc.parsed.language, &reg);
    Ok(strings(cx.vm, cycles))
}

fn get_numbering_systems(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    if let Some(nu) = loc.parsed.u_keyword("nu") {
        let nu = nu.to_owned();
        return Ok(strings(cx.vm, &[nu]));
    }
    let Some(matched) = best_available_locale(&loc.tag) else {
        return Ok(strings(cx.vm, &["latn"]));
    };
    let list: &[&str] = match matched {
        "ar" => &["latn", "arab"],
        "ar-AE" | "ar-EG" | "ar-IQ" | "ar-SA" => &["arab"],
        "fa" | "fa-AF" | "fa-IR" | "ps" | "pa-Arab" => &["arabext"],
        "hi" | "hi-IN" => &["latn", "deva"],
        "bn" | "bn-BD" | "bn-IN" | "as" => &["beng"],
        "mr" | "ne" => &["deva"],
        "my" => &["mymr"],
        _ => &["latn"],
    };
    Ok(strings(cx.vm, list))
}

fn get_text_info(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    let script = if let Some(ref sc) = loc.parsed.script {
        Some(sc.clone())
    } else {
        loc.parsed.maximize().script
    };
    let dir_val = match script.as_deref() {
        Some(sc) if RTL_SCRIPTS.binary_search(&sc).is_ok() => cx.vm.new_string("rtl"),
        Some(sc) if LTR_SCRIPTS.binary_search(&sc).is_ok() => cx.vm.new_string("ltr"),
        _ => JsValue::UNDEFINED,
    };
    Ok(record(cx.vm, &[("direction", dir_val)]))
}

fn get_time_zones(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    let Some(ref reg) = loc.parsed.region else {
        return Ok(JsValue::UNDEFINED);
    };
    let zones = time_zones_for_region(reg).unwrap_or(&[]);
    Ok(strings(cx.vm, zones))
}

fn get_week_info(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    let reg = effective_region(loc);
    let (mut first_day, weekend_days) = week_info_for_region(&reg);
    if let Some(fw) = loc.parsed.u_keyword("fw") {
        match fw {
            "mon" => first_day = 1,
            "tue" => first_day = 2,
            "wed" => first_day = 3,
            "thu" => first_day = 4,
            "fri" => first_day = 5,
            "sat" => first_day = 6,
            "sun" => first_day = 7,
            _ => {}
        }
    }
    let we_vals: Vec<JsValue> = weekend_days.iter().map(|&d| JsValue::from_i32(d as i32)).collect();
    let we_arr = JsValue::from_obj(cx.vm.new_array(we_vals));
    Ok(record(cx.vm, &[("firstDay", JsValue::from_i32(first_day as i32)), ("weekend", we_arr)]))
}
