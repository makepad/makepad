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
use super::{
    get_option, option_value, options_object, record, this_data, IntlData, IntlObject, LOCALE_KIND,
};
use crate::atom::Atom;
use crate::builtins::{arg, getter, methods};
use crate::error::JsResult;
use crate::object::{ObjectKind, PropFlags};
use crate::value::{JsValue, ObjId};
use crate::vm::{JsContext, Vm};

#[derive(Clone, Debug)]
pub struct IntlLocale {
    pub tag: String,
    pub(crate) parsed: ParsedLocale,
    pub calendar: Option<String>,
    pub collation: Option<String>,
    pub first_day_of_week: Option<String>,
    pub hour_cycle: Option<String>,
    pub case_first: Option<String>,
    pub numeric: bool,
    pub numbering_system: Option<String>,
}

impl IntlLocale {
    fn from_parsed(mut parsed: ParsedLocale) -> Self {
        parsed.canonicalize();
        let tag = parsed.format_tag();
        let calendar = parsed.u_keyword("ca").map(str::to_string);
        let collation = parsed.u_keyword("co").map(str::to_string);
        let first_day_of_week = parsed.u_keyword("fw").map(str::to_string);
        let hour_cycle = parsed.u_keyword("hc").map(str::to_string);
        let case_first = parsed.u_keyword("kf").map(str::to_string);
        let numeric = parsed.u_keyword("kn").is_some_and(|v| v.is_empty() || v == "true");
        let numbering_system = parsed.u_keyword("nu").map(str::to_string);
        IntlLocale {
            tag,
            parsed,
            calendar,
            collation,
            first_day_of_week,
            hour_cycle,
            case_first,
            numeric,
            numbering_system,
        }
    }
}

pub(super) fn install(vm: &mut Vm, intl: ObjId) {
    let proto = vm.new_object();
    vm.realm.intl_protos[LOCALE_KIND] = proto;
    let ctor = vm.new_native_fn("Locale", 1, construct, true);
    vm.define_value(ctor, Atom::PROTOTYPE, JsValue::from_obj(proto), PropFlags::NONE);
    vm.define_value(proto, Atom::CONSTRUCTOR, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    let key = vm.atoms.intern("Locale");
    vm.define_value(intl, key, JsValue::from_obj(ctor), PropFlags::HIDDEN);
    let tag = vm.new_string("Intl.Locale");
    vm.define_value(proto, Atom::SYM_TO_STRING_TAG, tag, PropFlags(PropFlags::CONFIGURABLE));

    methods(
        vm,
        proto,
        &[
            ("maximize", 0, maximize),
            ("minimize", 0, minimize),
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
        ("calendar", get_calendar),
        ("caseFirst", get_case_first),
        ("collation", get_collation),
        ("firstDayOfWeek", get_first_day_of_week),
        ("hourCycle", get_hour_cycle),
        ("language", get_language),
        ("numberingSystem", get_numbering_system),
        ("numeric", get_numeric),
        ("region", get_region),
        ("script", get_script),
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

fn construct(cx: &mut JsContext<'_>, _: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let nt = cx.vm.native_new_target;
    if nt.is_undefined() {
        return Err(cx.vm.type_error("Intl.Locale requires new"));
    }
    let default = cx.vm.realm.intl_protos[LOCALE_KIND];
    let proto = cx.prototype_for_new(nt, default)?;
    cx.root(JsValue::from_obj(proto));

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

    // Extension options in exact ECMA-402 order:
    // calendar, collation, firstDayOfWeek, hourCycle, caseFirst, numeric, numberingSystem
    let ca = opt_string(cx, o, "calendar")?;
    if let Some(ref c) = ca {
        if !is_valid_unicode_type(c) {
            return Err(cx.vm.range_error("Invalid calendar option"));
        }
    }
    let co = opt_string(cx, o, "collation")?;
    if let Some(ref c) = co {
        if !is_valid_unicode_type(c) {
            return Err(cx.vm.range_error("Invalid collation option"));
        }
    }
    let fw = opt_string(cx, o, "firstDayOfWeek")?;
    let fw_norm = if let Some(ref f) = fw {
        let mapped = weekday_to_u_value(f).to_ascii_lowercase();
        if !is_valid_unicode_type(&mapped) {
            return Err(cx.vm.range_error("Invalid firstDayOfWeek option"));
        }
        Some(mapped)
    } else {
        None
    };
    let hc = get_option(cx, o, "hourCycle", &["h11", "h12", "h23", "h24"], None)?;
    let kf = get_option(cx, o, "caseFirst", &["upper", "lower", "false"], None)?;
    let kn_val = option_value(cx, o, "numeric")?;
    let kn = if kn_val.is_undefined() { None } else { Some(cx.vm.truthy(kn_val)) };
    let nu = opt_string(cx, o, "numberingSystem")?;
    if let Some(ref n) = nu {
        if !is_valid_unicode_type(n) {
            return Err(cx.vm.range_error("Invalid numberingSystem option"));
        }
    }

    if let Some(c) = ca {
        parsed.set_u_keyword("ca", c.to_ascii_lowercase());
    }
    if let Some(c) = co {
        parsed.set_u_keyword("co", c.to_ascii_lowercase());
    }
    if let Some(f) = fw_norm {
        parsed.set_u_keyword("fw", f);
    }
    if let Some(h) = hc {
        parsed.set_u_keyword("hc", h.to_string());
    }
    if let Some(k) = kf {
        parsed.set_u_keyword("kf", k.to_string());
    }
    if let Some(n) = kn {
        parsed.set_u_keyword("kn", if n { "true" } else { "false" }.to_string());
    }
    if let Some(n) = nu {
        parsed.set_u_keyword("nu", n.to_ascii_lowercase());
    }

    let loc = IntlLocale::from_parsed(parsed);
    Ok(alloc_locale(cx, proto, loc))
}

fn alloc_locale(cx: &mut JsContext<'_>, proto: ObjId, loc: IntlLocale) -> JsValue {
    cx.vm.heap.note_alloc(std::mem::size_of::<IntlObject>());
    JsValue::from_obj(cx.vm.alloc_object(
        Some(proto),
        ObjectKind::Intl(Box::new(IntlObject { data: IntlData::Locale(loc), bound: None })),
    ))
}

fn this_locale(cx: &mut JsContext<'_>, this: JsValue) -> JsResult<IntlLocale> {
    let (_, data) = this_data(cx, this, LOCALE_KIND)?;
    let IntlData::Locale(loc) = data else { unreachable!() };
    Ok(loc)
}

fn maximize(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    let max = IntlLocale::from_parsed(loc.parsed.maximize());
    let proto = cx.vm.realm.intl_protos[LOCALE_KIND];
    Ok(alloc_locale(cx, proto, max))
}

fn minimize(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    let min = IntlLocale::from_parsed(loc.parsed.minimize());
    let proto = cx.vm.realm.intl_protos[LOCALE_KIND];
    Ok(alloc_locale(cx, proto, min))
}

fn to_string(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    Ok(cx.vm.new_string(&loc.tag))
}

fn get_base_name(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    Ok(cx.vm.new_string(&loc.parsed.base_name()))
}

fn get_calendar(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    Ok(loc.calendar.as_deref().map_or(JsValue::UNDEFINED, |s| cx.vm.new_string(s)))
}

fn get_case_first(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    Ok(loc.case_first.as_deref().map_or(JsValue::UNDEFINED, |s| cx.vm.new_string(s)))
}

fn get_collation(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    Ok(loc.collation.as_deref().map_or(JsValue::UNDEFINED, |s| cx.vm.new_string(s)))
}

fn get_first_day_of_week(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    Ok(loc.first_day_of_week.as_deref().map_or(JsValue::UNDEFINED, |s| cx.vm.new_string(s)))
}

fn get_hour_cycle(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    Ok(loc.hour_cycle.as_deref().map_or(JsValue::UNDEFINED, |s| cx.vm.new_string(s)))
}

fn get_language(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    Ok(cx.vm.new_string(&loc.parsed.language))
}

fn get_numbering_system(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    Ok(loc.numbering_system.as_deref().map_or(JsValue::UNDEFINED, |s| cx.vm.new_string(s)))
}

fn get_numeric(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    Ok(JsValue::from_bool(loc.numeric))
}

fn get_region(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    Ok(loc.parsed.region.as_deref().map_or(JsValue::UNDEFINED, |s| cx.vm.new_string(s)))
}

fn get_script(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    Ok(loc.parsed.script.as_deref().map_or(JsValue::UNDEFINED, |s| cx.vm.new_string(s)))
}

fn get_variants(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    if loc.parsed.variants.is_empty() {
        Ok(JsValue::UNDEFINED)
    } else {
        Ok(cx.vm.new_string(&loc.parsed.variants.join("-")))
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

fn string_array(vm: &mut Vm, items: &[&str]) -> JsValue {
    let vals = items.iter().map(|s| vm.new_string(s)).collect();
    JsValue::from_obj(vm.new_array(vals))
}

fn get_calendars(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    if let Some(ref ca) = loc.calendar {
        if !ca.is_empty() {
            return Ok(string_array(cx.vm, &[ca.as_str()]));
        }
    }
    let reg = effective_region(&loc);
    Ok(string_array(cx.vm, default_calendars_for_region(&reg)))
}

fn get_collations(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    if let Some(ref co) = loc.collation {
        return Ok(string_array(cx.vm, &[co.as_str()]));
    }
    let list: &[&str] = match loc.parsed.language.as_str() {
        "zh" => &["emoji", "eor", "pinyin", "stroke", "zhuyin"],
        "de" => &["emoji", "eor", "phonebk"],
        "es" => &["emoji", "eor", "trad"],
        "ko" => &["emoji", "eor", "searchjl"],
        _ => &["emoji", "eor"],
    };
    Ok(string_array(cx.vm, list))
}

fn get_hour_cycles(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    if let Some(ref hc) = loc.hour_cycle {
        if !hc.is_empty() {
            return Ok(string_array(cx.vm, &[hc.as_str()]));
        }
    }
    let reg = effective_region(&loc);
    Ok(string_array(cx.vm, default_hour_cycles(&loc.parsed.language, &reg)))
}

fn get_numbering_systems(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    if let Some(ref nu) = loc.numbering_system {
        return Ok(string_array(cx.vm, &[nu.as_str()]));
    }
    let Some(matched) = best_available_locale(&loc.tag) else {
        return Ok(string_array(cx.vm, &["latn"]));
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
    Ok(string_array(cx.vm, list))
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
    Ok(string_array(cx.vm, zones))
}

fn get_week_info(cx: &mut JsContext<'_>, this: JsValue, _: &[JsValue]) -> JsResult<JsValue> {
    let loc = this_locale(cx, this)?;
    let reg = effective_region(&loc);
    let (mut first_day, weekend_days) = week_info_for_region(&reg);
    if let Some(ref fw) = loc.first_day_of_week {
        match fw.as_str() {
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
