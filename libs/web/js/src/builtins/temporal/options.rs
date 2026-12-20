//! Shared TC39 Temporal argument coercion and options extraction helpers,
//! preserving exact specification property-lookup order.

use super::calendars::{CalFieldErr, CalendarId, DateFields};
use super::iso::*;
use super::parse::*;
use super::rounding::*;
use super::{get_temporal, TemporalObj};
use crate::bigint::JsBigInt;
use crate::error::JsResult;
use crate::value::JsValue;
use crate::vm::JsContext;

/// `ToIntegerWithTruncation(v)`: `ToNumber(v)`, reject NaN/±Infinity with RangeError, truncate to integer.
pub fn to_int_trunc(cx: &mut JsContext<'_>, v: JsValue) -> JsResult<i64> {
    let n = cx.to_number(v)?;
    if !n.is_finite() {
        return Err(cx.vm.range_error("Expected a finite number"));
    }
    let t = n.trunc();
    if t < (i64::MIN as f64) || t > (i64::MAX as f64) {
        return Err(cx.vm.range_error("Integer out of range"));
    }
    Ok(t as i64)
}

/// `ToIntegerIfIntegral(v)`: `ToNumber(v)`, reject NaN/±Infinity/non-integral with RangeError.
pub fn to_int_if_integral(cx: &mut JsContext<'_>, v: JsValue) -> JsResult<f64> {
    let n = cx.to_number(v)?;
    if !n.is_finite() || n.fract() != 0.0 {
        return Err(cx.vm.range_error("Expected an integral finite number"));
    }
    Ok(if n == 0.0 { 0.0 } else { n })
}

/// `ToPositiveIntegerWithTruncation(v)`: `ToIntegerWithTruncation(v)`, reject `<= 0` with RangeError.
pub fn to_pos_int_trunc(cx: &mut JsContext<'_>, v: JsValue) -> JsResult<i64> {
    let n = to_int_trunc(cx, v)?;
    if n <= 0 {
        return Err(cx.vm.range_error("Expected a positive integer"));
    }
    Ok(n)
}

/// `ToBigInt(v)` converted to `i128` and range-checked for Instant (`±8.64e21`).
pub fn to_epoch_ns(cx: &mut JsContext<'_>, v: JsValue) -> JsResult<i128> {
    let bi = cx.to_bigint(v)?;
    let ns = cx.vm.bigint_of(bi).and_then(JsBigInt::to_i128);
    match ns {
        Some(n) if instant_within_limits(n) => Ok(n),
        _ => Err(cx.vm.range_error("Epoch nanoseconds out of Temporal range")),
    }
}

/// `GetOptionsObject(options)`: `undefined` -> `None`; object -> `Some(options)`; else TypeError.
pub fn get_options_obj(cx: &mut JsContext<'_>, v: JsValue) -> JsResult<Option<JsValue>> {
    if v.is_undefined() {
        Ok(None)
    } else if v.is_object() {
        Ok(Some(v))
    } else {
        Err(cx.vm.type_error("Temporal options must be an object or undefined"))
    }
}

/// Reads an optional string option from `opts` and validates it against `allowed`.
pub fn get_str_option(
    cx: &mut JsContext<'_>,
    opts: Option<JsValue>,
    name: &str,
    allowed: &[&str],
    default: Option<&str>,
) -> JsResult<Option<String>> {
    let Some(o) = opts else {
        return Ok(default.map(str::to_string));
    };
    let v = cx.get_named(o, name)?;
    if v.is_undefined() {
        return Ok(default.map(str::to_string));
    }
    let s = cx.to_string(v)?.to_string();
    if !allowed.is_empty() && !allowed.iter().any(|&a| a == s) {
        return Err(cx.vm.range_error(&format!("Invalid value '{s}' for option '{name}'")));
    }
    Ok(Some(s))
}

pub fn get_overflow_option(cx: &mut JsContext<'_>, opts: Option<JsValue>) -> JsResult<Overflow> {
    match get_str_option(cx, opts, "overflow", &["constrain", "reject"], Some("constrain"))?.as_deref() {
        Some("reject") => Ok(Overflow::Reject),
        _ => Ok(Overflow::Constrain),
    }
}

/// Read overflow when it is the only option.
pub(super) fn overflow_from_options(cx: &mut JsContext<'_>, value: JsValue) -> JsResult<Overflow> {
    let opts = get_options_obj(cx, value)?;
    get_overflow_option(cx, opts)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disambiguation {
    Compatible,
    Earlier,
    Later,
    Reject,
}

impl Disambiguation {
    pub fn as_str(self) -> &'static str {
        match self {
            Disambiguation::Compatible => "compatible",
            Disambiguation::Earlier => "earlier",
            Disambiguation::Later => "later",
            Disambiguation::Reject => "reject",
        }
    }
}

pub fn get_disambiguation_option(cx: &mut JsContext<'_>, opts: Option<JsValue>) -> JsResult<Disambiguation> {
    match get_str_option(cx, opts, "disambiguation", &["compatible", "earlier", "later", "reject"], Some("compatible"))?.as_deref() {
        Some("earlier") => Ok(Disambiguation::Earlier),
        Some("later") => Ok(Disambiguation::Later),
        Some("reject") => Ok(Disambiguation::Reject),
        _ => Ok(Disambiguation::Compatible),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OffsetOption {
    Prefer,
    Use,
    Ignore,
    Reject,
}

pub fn get_offset_option(cx: &mut JsContext<'_>, opts: Option<JsValue>, default: &str) -> JsResult<OffsetOption> {
    match get_str_option(cx, opts, "offset", &["prefer", "use", "ignore", "reject"], Some(default))?.as_deref() {
        Some("prefer") => Ok(OffsetOption::Prefer),
        Some("use") => Ok(OffsetOption::Use),
        Some("ignore") => Ok(OffsetOption::Ignore),
        _ => Ok(OffsetOption::Reject),
    }
}

pub fn get_show_calendar_option(cx: &mut JsContext<'_>, opts: Option<JsValue>) -> JsResult<ShowCalendar> {
    match get_str_option(cx, opts, "calendarName", &["auto", "always", "never", "critical"], Some("auto"))?.as_deref() {
        Some("always") => Ok(ShowCalendar::Always),
        Some("never") => Ok(ShowCalendar::Never),
        Some("critical") => Ok(ShowCalendar::Critical),
        _ => Ok(ShowCalendar::Auto),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShowTimeZone {
    Auto,
    Never,
    Critical,
}

pub fn get_show_tz_option(cx: &mut JsContext<'_>, opts: Option<JsValue>) -> JsResult<ShowTimeZone> {
    match get_str_option(cx, opts, "timeZoneName", &["auto", "never", "critical"], Some("auto"))?.as_deref() {
        Some("never") => Ok(ShowTimeZone::Never),
        Some("critical") => Ok(ShowTimeZone::Critical),
        _ => Ok(ShowTimeZone::Auto),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShowOffset {
    Auto,
    Never,
}

pub fn get_show_offset_option(cx: &mut JsContext<'_>, opts: Option<JsValue>) -> JsResult<ShowOffset> {
    match get_str_option(cx, opts, "offset", &["auto", "never"], Some("auto"))?.as_deref() {
        Some("never") => Ok(ShowOffset::Never),
        _ => Ok(ShowOffset::Auto),
    }
}

pub fn get_rounding_mode_option(cx: &mut JsContext<'_>, opts: Option<JsValue>, default: RoundingMode) -> JsResult<RoundingMode> {
    let Some(o) = opts else { return Ok(default); };
    let v = cx.get_named(o, "roundingMode")?;
    if v.is_undefined() {
        return Ok(default);
    }
    let s = cx.to_string(v)?;
    RoundingMode::parse(&s).ok_or_else(|| cx.vm.range_error("Invalid roundingMode"))
}

pub fn get_rounding_increment_option(cx: &mut JsContext<'_>, opts: Option<JsValue>) -> JsResult<u64> {
    let Some(o) = opts else { return Ok(1); };
    let v = cx.get_named(o, "roundingIncrement")?;
    if v.is_undefined() {
        return Ok(1);
    }
    let n = cx.to_number(v)?;
    if !n.is_finite() {
        return Err(cx.vm.range_error("roundingIncrement must be finite"));
    }
    let i = n.trunc();
    if !(1.0..=1_000_000_000.0).contains(&i) {
        return Err(cx.vm.range_error("roundingIncrement out of range"));
    }
    Ok(i as u64)
}

pub fn validate_rounding_increment(cx: &mut JsContext<'_>, inc: u64, max: u64, inclusive: bool) -> JsResult<()> {
    let ok = if inclusive { inc <= max && max % inc == 0 } else { inc < max && max % inc == 0 };
    if !ok {
        return Err(cx.vm.range_error("Invalid roundingIncrement for unit"));
    }
    Ok(())
}

/// Reads `fractionalSecondDigits` option: `undefined | "auto"` -> `None`, integer `0..=9` -> `Some(d)`.
pub fn get_frac_digits_option(cx: &mut JsContext<'_>, opts: Option<JsValue>) -> JsResult<Option<u8>> {
    let Some(o) = opts else { return Ok(None); };
    let v = cx.get_named(o, "fractionalSecondDigits")?;
    if v.is_undefined() {
        return Ok(None);
    }
    if !v.is_number() {
        let s = cx.to_string(v)?;
        if &*s == "auto" {
            return Ok(None);
        }
        return Err(cx.vm.range_error("Invalid fractionalSecondDigits"));
    }
    let n = v.as_number().unwrap();
    if !n.is_finite() {
        return Err(cx.vm.range_error("Invalid fractionalSecondDigits"));
    }
    let f = n.floor();
    if !(0.0..=9.0).contains(&f) {
        return Err(cx.vm.range_error("fractionalSecondDigits out of range 0..9"));
    }
    Ok(Some(f as u8))
}

#[derive(Clone, Copy)]
pub enum UnitGroup {
    Date,
    Time,
    DateTime,
}

impl UnitGroup {
    pub fn contains(self, u: Unit) -> bool {
        match self {
            UnitGroup::Date => u.is_date(),
            UnitGroup::Time => !u.is_date(),
            UnitGroup::DateTime => true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnitOpt {
    Undefined,
    Auto,
    Unit(Unit),
}

/// Reads and parses a Temporal unit option without rejecting disallowed unit groups yet,
/// so callers can read all remaining options before algorithmic unit validation.
pub fn get_unit_opt_raw(
    cx: &mut JsContext<'_>,
    opts: Option<JsValue>,
    name: &str,
    allow_auto: bool,
) -> JsResult<UnitOpt> {
    let v = match opts {
        Some(o) => cx.get_named(o, name)?,
        None => JsValue::UNDEFINED,
    };
    if v.is_undefined() {
        return Ok(UnitOpt::Undefined);
    }
    let s = cx.to_string(v)?;
    if allow_auto && &*s == "auto" {
        return Ok(UnitOpt::Auto);
    }
    let u = Unit::parse(&s).ok_or_else(|| cx.vm.range_error(&format!("Invalid unit '{s}'")))?;
    Ok(UnitOpt::Unit(u))
}

/// `GetTemporalUnitValuedOption(opts, key, group, allow_auto, required)`
pub fn get_unit_option(
    cx: &mut JsContext<'_>,
    opts: Option<JsValue>,
    name: &str,
    group: UnitGroup,
    allow_auto: bool,
    required: bool,
) -> JsResult<Option<Unit>> {
    match get_unit_opt_raw(cx, opts, name, allow_auto)? {
        UnitOpt::Undefined => {
            if required {
                Err(cx.vm.range_error(&format!("Missing required option '{name}'")))
            } else {
                Ok(None)
            }
        }
        UnitOpt::Auto => Ok(None),
        UnitOpt::Unit(u) => {
            if !group.contains(u) {
                return Err(cx.vm.range_error(&format!("Unit not allowed for '{name}'")));
            }
            Ok(Some(u))
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RoundTarget {
    Instant,
    PlainTime,
    PlainDateTime,
    ZonedDateTime,
}

impl RoundTarget {
    /// Read roundingIncrement, roundingMode and smallestUnit in specification order.
    pub fn settings(self, cx: &mut JsContext<'_>, value: JsValue) -> JsResult<(Unit, u64, RoundingMode)> {
        let opts = if value.is_string() {
            None
        } else if value.is_object() {
            Some(value)
        } else if self == Self::Instant {
            return Err(cx.vm.type_error("round requires a unit string or options object"));
        } else {
            return Err(cx.vm.type_error(&format!("{self:?}.prototype.round requires a unit or options object")));
        };
        let inc = get_rounding_increment_option(cx, opts)?;
        let mode = get_rounding_mode_option(cx, opts, RoundingMode::HalfExpand)?;
        let group = match self {
            Self::Instant | Self::PlainTime => UnitGroup::Time,
            Self::PlainDateTime | Self::ZonedDateTime => UnitGroup::DateTime,
        };
        let unit = if opts.is_none() {
            let name = cx.to_string(value)?;
            Unit::parse(&name).ok_or_else(|| cx.vm.range_error("Invalid smallestUnit"))?
        } else {
            get_unit_option(cx, opts, "smallestUnit", group, false, true)?
                .ok_or_else(|| cx.vm.range_error("Missing required option 'smallestUnit'"))?
        };
        if !group.contains(unit) || unit.is_calendar() {
            return Err(cx.vm.range_error(&format!("Invalid smallestUnit for {self:?}.round")));
        }
        if unit == Unit::Day {
            if inc != 1 {
                return Err(cx.vm.range_error("roundingIncrement must be 1 for day"));
            }
        } else if self == Self::Instant {
            let ns = unit.ns().ok_or_else(|| cx.vm.range_error("Invalid unit"))?;
            validate_rounding_increment(cx, inc, NS_PER_DAY as u64 / ns as u64, true)?;
        } else if let Some(max) = unit.max_time_increment() {
            validate_rounding_increment(cx, inc, max as u64, false)?;
        }
        Ok((unit, inc, mode))
    }
}

/// Validates a `smallestUnit` / `fractionalSecondDigits` combination for `toString`.
pub fn resolve_to_string_precision(
    cx: &mut JsContext<'_>,
    digits: Option<u8>,
    su: UnitOpt,
    allow_minute: bool,
) -> JsResult<Precision> {
    let UnitOpt::Unit(unit) = su else {
        return Ok(digits.map_or(Precision::Auto, Precision::Fixed));
    };
    Ok(match unit {
        Unit::Minute if allow_minute => Precision::Minute,
        Unit::Second => Precision::Fixed(0),
        Unit::Millisecond => Precision::Fixed(3),
        Unit::Microsecond => Precision::Fixed(6),
        Unit::Nanosecond => Precision::Fixed(9),
        _ => return Err(cx.vm.range_error("Invalid smallestUnit for toString")),
    })
}

/// `GetTemporalShowFractionalSecondDigitsOption` + `smallestUnit` + `roundingMode` for `toString`.
/// Exact TC39 property lookup order: `fractionalSecondDigits`, `roundingMode`, `smallestUnit`.
pub fn to_string_precision(
    cx: &mut JsContext<'_>,
    opts: Option<JsValue>,
    allow_minute: bool,
) -> JsResult<(Precision, RoundingMode)> {
    let digits = get_frac_digits_option(cx, opts)?;
    let mode = get_rounding_mode_option(cx, opts, RoundingMode::Trunc)?;
    let su = get_unit_opt_raw(cx, opts, "smallestUnit", false)?;
    let prec = resolve_to_string_precision(cx, digits, su, allow_minute)?;
    Ok((prec, mode))
}

/// Computes rounding increment (in nanoseconds) for `toString` `fractionalSecondDigits`.
pub fn precision_round_inc_ns(prec: Precision) -> Option<i128> {
    match prec {
        Precision::Auto => None,
        Precision::Minute => Some(NS_PER_MIN),
        Precision::Fixed(d) => {
            let pow = 10i128.pow(9 - d as u32);
            Some(pow)
        }
    }
}

/// Converts `CalFieldErr` into the appropriate JS `TypeError` or `RangeError`.
pub fn cal_field_err(cx: &mut JsContext<'_>, e: CalFieldErr) -> crate::error::JsException {
    match e {
        CalFieldErr::Type(msg) => cx.vm.type_error(msg),
        CalFieldErr::Range(msg) => cx.vm.range_error(msg),
    }
}

/// Converts a property-bag `era` value via `ToPrimitive(v, string)` (rejecting non-strings with TypeError).
pub fn to_era_prop(cx: &mut JsContext<'_>, v: JsValue) -> JsResult<String> {
    let prim = cx.to_primitive(v, crate::value::Hint::String)?;
    if !prim.is_string() {
        return Err(cx.vm.type_error("era must be a string"));
    }
    Ok(cx.to_string(prim)?.to_string())
}

/// `ToTemporalCalendarIdentifier(v)` — accepts Temporal objects with calendar OR string (calendar ID or ISO string).
pub fn to_calendar_id(cx: &mut JsContext<'_>, v: JsValue) -> JsResult<CalendarId> {
    if let Some(t) = get_temporal(cx.vm, v) {
        match *t {
            TemporalObj::PlainDate { cal, .. }
            | TemporalObj::PlainDateTime { cal, .. }
            | TemporalObj::PlainYearMonth { cal, .. }
            | TemporalObj::PlainMonthDay { cal, .. }
            | TemporalObj::ZonedDateTime { cal, .. } => return Ok(cal),
            _ => {}
        }
    }
    if !v.is_string() {
        return Err(cx.vm.type_error("Calendar must be a string or Temporal object"));
    }
    let s = cx.to_string(v)?;
    parse_calendar_from_string(&s).map_err(|e| cx.vm.range_error(e))
}

/// Constructor calendar parameter (`CanonicalizeCalendar`).
pub fn require_calendar_ctor_arg(cx: &mut JsContext<'_>, v: JsValue) -> JsResult<CalendarId> {
    if v.is_undefined() {
        return Ok(CalendarId::Iso8601);
    }
    if !v.is_string() {
        return Err(cx.vm.type_error("Calendar must be a string"));
    }
    let s = cx.to_string(v)?;
    canonicalize_calendar(&s).map_err(|e| cx.vm.range_error(e))
}

/// `ToTemporalTimeZoneIdentifier(v)`: accepts `ZonedDateTime` or string (TZ ID or ISO string).
pub fn to_timezone_id(cx: &mut JsContext<'_>, v: JsValue) -> JsResult<TimeZone> {
    if let Some(TemporalObj::ZonedDateTime { tz, .. }) = get_temporal(cx.vm, v) {
        return Ok(*tz);
    }
    if !v.is_string() {
        return Err(cx.vm.type_error("Time zone must be a string or Temporal.ZonedDateTime"));
    }
    let s = cx.to_string(v)?;
    parse_timezone_from_string(&s).map_err(|e| cx.vm.range_error(e))
}

/// Constructor time zone parameter: ONLY string (no ISO datetime strings, no sub-minute offsets).
pub fn require_timezone_ctor_arg(cx: &mut JsContext<'_>, v: JsValue) -> JsResult<TimeZone> {
    if !v.is_string() {
        return Err(cx.vm.type_error("Time zone must be a string"));
    }
    let s = cx.to_string(v)?;
    parse_timezone_identifier(&s).map_err(|e| cx.vm.range_error(e))
}

/// Rejects Temporal objects or objects with `calendar`/`timeZone` where forbidden, or extracts options.
pub fn reject_temporal_like_object(cx: &mut JsContext<'_>, v: JsValue) -> JsResult<()> {
    if get_temporal(cx.vm, v).is_some() {
        return Err(cx.vm.type_error("Cannot pass a Temporal object to with()"));
    }
    if v.is_object() {
        let cal = cx.get_named(v, "calendar")?;
        if !cal.is_undefined() {
            return Err(cx.vm.type_error("with() argument cannot have a calendar property"));
        }
        let tz = cx.get_named(v, "timeZone")?;
        if !tz.is_undefined() {
            return Err(cx.vm.type_error("with() argument cannot have a timeZone property"));
        }
    }
    Ok(())
}

/// Which properties PrepareCalendarFields and ToTemporalTimeRecord observe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FieldSet {
    PlainDate,
    PlainDateTime,
    PlainYearMonth,
    PlainMonthDay,
    PlainTime,
    ZonedDateTime,
}

/// Coerced fields. A missing value is distinct from zero until the receiver's
/// defaults and the overflow option are known.
#[derive(Default, PartialEq)]
pub(super) struct Fields {
    pub date: DateFields,
    hour: Option<i64>,
    microsecond: Option<i64>,
    millisecond: Option<i64>,
    minute: Option<i64>,
    nanosecond: Option<i64>,
    pub offset: Option<i64>,
    second: Option<i64>,
    pub time_zone: Option<TimeZone>,
}

pub(super) fn field<T>(
    cx: &mut JsContext<'_>,
    bag: JsValue,
    name: &str,
    convert: impl FnOnce(&mut JsContext<'_>, JsValue) -> JsResult<T>,
) -> JsResult<Option<T>> {
    let value = cx.get_named(bag, name)?;
    if value.is_undefined() { Ok(None) } else { convert(cx, value).map(Some) }
}

impl FieldSet {
    pub fn from_bag(self, cx: &mut JsContext<'_>, bag: JsValue) -> JsResult<(CalendarId, Fields)> {
        let cal = if self == Self::PlainTime {
            CalendarId::Iso8601
        } else {
            field(cx, bag, "calendar", to_calendar_id)?.unwrap_or_default()
        };
        let fields = self.read(cx, bag, cal, true)?;
        if self == Self::PlainTime && fields == Fields::default() {
            return Err(cx.vm.type_error("PlainTime property bag has no recognized time fields"));
        }
        Ok((cal, fields))
    }

    pub fn partial(self, cx: &mut JsContext<'_>, bag: JsValue, cal: CalendarId) -> JsResult<Fields> {
        if !bag.is_object() {
            return Err(cx.vm.type_error(&format!("{self:?}.prototype.with requires an object")));
        }
        reject_temporal_like_object(cx, bag)?;
        let fields = self.read(cx, bag, cal, false)?;
        if fields == Fields::default() {
            let required = match self {
                Self::PlainDate => "date field",
                Self::PlainTime => "time field",
                _ => "field",
            };
            return Err(cx.vm.type_error(&format!("{self:?}.prototype.with requires at least one {required}")));
        }
        Ok(fields)
    }

    // Alphabetical property read + immediate coercion order is observable.
    // with() already checked timeZone and must not read it a second time.
    fn read(self, cx: &mut JsContext<'_>, bag: JsValue, cal: CalendarId, read_zone: bool) -> JsResult<Fields> {
        let date = self != Self::PlainTime;
        let time = matches!(self, Self::PlainTime | Self::PlainDateTime | Self::ZonedDateTime);
        let mut fields = Fields::default();
        if date {
            if self != Self::PlainYearMonth {
                fields.date.day = field(cx, bag, "day", to_pos_int_trunc)?;
            }
            if cal.has_eras() {
                fields.date.era = field(cx, bag, "era", to_era_prop)?;
                fields.date.era_year = field(cx, bag, "eraYear", to_int_trunc)?;
            }
        }
        if time {
            fields.hour = field(cx, bag, "hour", to_int_trunc)?;
            fields.microsecond = field(cx, bag, "microsecond", to_int_trunc)?;
            fields.millisecond = field(cx, bag, "millisecond", to_int_trunc)?;
            fields.minute = field(cx, bag, "minute", to_int_trunc)?;
        }
        if date {
            fields.date.month = field(cx, bag, "month", to_pos_int_trunc)?;
            fields.date.month_code = field(cx, bag, "monthCode", parse_month_code_prop)?;
        }
        if time {
            fields.nanosecond = field(cx, bag, "nanosecond", to_int_trunc)?;
            if self == Self::ZonedDateTime {
                fields.offset = field(cx, bag, "offset", to_offset_string_prop)?;
            }
            fields.second = field(cx, bag, "second", to_int_trunc)?;
            if self == Self::ZonedDateTime && read_zone {
                fields.time_zone = field(cx, bag, "timeZone", to_timezone_id)?;
            }
        }
        if date {
            fields.date.year = field(cx, bag, "year", to_int_trunc)?;
        }
        Ok(fields)
    }
}

impl Fields {
    pub fn time(&self, cx: &mut JsContext<'_>, defaults: IsoTime, overflow: Overflow) -> JsResult<IsoTime> {
        regulate_iso_time(
            self.hour.unwrap_or(defaults.hour as i64),
            self.minute.unwrap_or(defaults.minute as i64),
            self.second.unwrap_or(defaults.second as i64),
            self.millisecond.unwrap_or(defaults.ms as i64),
            self.microsecond.unwrap_or(defaults.us as i64),
            self.nanosecond.unwrap_or(defaults.ns as i64),
            overflow,
        )
        .map_err(|e| cx.vm.range_error(e))
    }
}

/// Shared `GetDifferenceSettings` (exact TC39 alphabetical option read order:
/// `largestUnit`, `roundingIncrement`, `roundingMode`, `smallestUnit`).
pub struct DiffSettings {
    pub largest: Unit,
    pub smallest: Unit,
    pub increment: u64,
    pub mode: RoundingMode,
}

pub fn get_difference_settings(
    cx: &mut JsContext<'_>,
    opts: Option<JsValue>,
    group: UnitGroup,
    fallback_largest: Unit,
    fallback_smallest: Unit,
    is_since: bool,
) -> JsResult<DiffSettings> {
    let lu_raw = get_unit_opt_raw(cx, opts, "largestUnit", true)?;
    let inc = get_rounding_increment_option(cx, opts)?;
    let raw_mode = get_rounding_mode_option(cx, opts, RoundingMode::Trunc)?;
    let su_raw = get_unit_opt_raw(cx, opts, "smallestUnit", false)?;
    let lu = match lu_raw {
        UnitOpt::Undefined | UnitOpt::Auto => None,
        UnitOpt::Unit(u) => {
            if !group.contains(u) {
                return Err(cx.vm.range_error("largestUnit not allowed"));
            }
            Some(u)
        }
    };
    let su = match su_raw {
        UnitOpt::Undefined | UnitOpt::Auto => None,
        UnitOpt::Unit(u) => {
            if !group.contains(u) {
                return Err(cx.vm.range_error("smallestUnit not allowed"));
            }
            Some(u)
        }
    };
    let smallest = su.unwrap_or(fallback_smallest);
    let largest = match lu {
        Some(u) => u,
        None => fallback_largest.min(smallest),
    };
    if largest > smallest {
        return Err(cx.vm.range_error("largestUnit cannot be smaller than smallestUnit"));
    }
    if let Some(max) = smallest.max_time_increment() {
        validate_rounding_increment(cx, inc, max as u64, false)?;
    } else if inc != 1 && !matches!(smallest, Unit::Year | Unit::Month | Unit::Week | Unit::Day) {
        return Err(cx.vm.range_error("Invalid roundingIncrement"));
    }
    let mode = if is_since { raw_mode.negate() } else { raw_mode };
    Ok(DiffSettings { largest, smallest, increment: inc, mode })
}

fn offset_matches(actual_ns: i64, expected_ns: i64, match_minutes: bool) -> bool {
    if actual_ns == expected_ns {
        return true;
    }
    if !match_minutes {
        return false;
    }
    round_to_increment(actual_ns as i128, NS_PER_MIN, RoundingMode::HalfExpand) as i64 == expected_ns
}

/// Resolves wall-clock `IsoDateTime` + optional UTC offset into an epoch nanosecond
/// instant for `TimeZone`, applying `InterpretISODateTimeOffset` limits.
pub fn resolve_zdt_instant(
    cx: &mut JsContext<'_>,
    dt: IsoDateTime,
    tz: TimeZone,
    parsed_offset: Option<i64>,
    offset_opt: OffsetOption,
    disamb: Disambiguation,
    is_z: bool,
    match_minutes: bool,
) -> JsResult<i128> {
    let epoch_ns = if is_z {
        epoch_ns_from_dt(dt)
    } else if let Some(off) = parsed_offset {
        match offset_opt {
            OffsetOption::Use => epoch_ns_from_dt(dt) - off as i128,
            OffsetOption::Ignore => tz
                .disambiguate(epoch_ns_from_dt(dt), disamb.as_str())
                .map_err(|e| cx.vm.range_error(e))?,
            OffsetOption::Prefer | OffsetOption::Reject => {
                if !iso_days_within_range(dt.date) {
                    return Err(cx.vm.range_error("ZonedDateTime wall-clock time out of range"));
                }
                let local_ns = epoch_ns_from_dt(dt);
                let possible = tz.possible_instants(local_ns);
                if let Some(found) = possible
                    .into_iter()
                    .find(|&c| offset_matches(tz.offset_ns_at(c), off, match_minutes))
                {
                    found
                } else if offset_opt == OffsetOption::Reject {
                    return Err(cx.vm.range_error("UTC offset does not match time zone"));
                } else {
                    tz.disambiguate(local_ns, disamb.as_str())
                        .map_err(|e| cx.vm.range_error(e))?
                }
            }
        }
    } else {
        tz.disambiguate(epoch_ns_from_dt(dt), disamb.as_str())
            .map_err(|e| cx.vm.range_error(e))?
    };
    if !instant_within_limits(epoch_ns) {
        return Err(cx.vm.range_error("ZonedDateTime out of range"));
    }
    Ok(epoch_ns)
}

pub(super) fn resolve_zoned_iso(
    cx: &mut JsContext<'_>,
    parsed: &ParsedIso<'_>,
    tz: TimeZone,
    offset: OffsetOption,
    disamb: Disambiguation,
) -> JsResult<i128> {
    let date = parsed.date;
    let Some(time) = parsed.time else {
        return tz.start_of_day_ns(date).map_err(|e| cx.vm.range_error(e));
    };
    resolve_zdt_instant(
        cx, IsoDateTime { date, time }, tz, parsed.offset_ns, offset, disamb, parsed.z,
        !parsed.offset_has_subminute,
    )
}

#[derive(Clone, Copy, Debug)]
pub enum RelativeTo {
    Plain(IsoDate, CalendarId),
    Zoned(i128, TimeZone, CalendarId),
}

/// Parses `relativeTo` option for `Duration.{compare, round, total}`.
pub fn get_relative_to(cx: &mut JsContext<'_>, opts: Option<JsValue>) -> JsResult<Option<RelativeTo>> {
    let Some(o) = opts else { return Ok(None); };
    let v = cx.get_named(o, "relativeTo")?;
    if v.is_undefined() {
        return Ok(None);
    }
    if let Some(t) = get_temporal(cx.vm, v) {
        return match *t {
            TemporalObj::PlainDate { date, cal } => Ok(Some(RelativeTo::Plain(date, cal))),
            TemporalObj::PlainDateTime { dt, cal } => Ok(Some(RelativeTo::Plain(dt.date, cal))),
            TemporalObj::ZonedDateTime { epoch_ns, tz, cal } => Ok(Some(RelativeTo::Zoned(epoch_ns, tz, cal))),
            _ => Err(cx.vm.range_error("Invalid Temporal object for relativeTo")),
        };
    }
    if v.is_string() {
        let s = cx.to_string(v)?;
        let p = parse_iso_date_time_str(&s).map_err(|e| cx.vm.range_error(e))?;
        let cal = p.calendar;
        let date = p.date;
        if let Some(tz_name) = p.tz_annotation {
            let tz = parse_timezone_identifier(tz_name).map_err(|e| cx.vm.range_error(e))?;
            let epoch_ns = resolve_zoned_iso(cx, &p, tz, OffsetOption::Reject, Disambiguation::Compatible)?;
            return Ok(Some(RelativeTo::Zoned(epoch_ns, tz, cal)));
        }
        if p.z {
            return Err(cx.vm.range_error("relativeTo cannot use Z without time zone annotation"));
        }
        if !iso_date_within_limits(date) {
            return Err(cx.vm.range_error("relativeTo out of range"));
        }
        return Ok(Some(RelativeTo::Plain(date, cal)));
    }
    if !v.is_object() {
        return Err(cx.vm.type_error("relativeTo must be an object or string"));
    }
    let (cal, fields) = FieldSet::ZonedDateTime.from_bag(cx, v)?;
    let date = fields.date.resolve(cal, Overflow::Constrain).map_err(|e| cal_field_err(cx, e))?;
    if let Some(tz) = fields.time_zone {
        let time = fields.time(cx, IsoTime::default(), Overflow::Constrain)?;
        let epoch_ns = resolve_zdt_instant(
            cx,
            IsoDateTime { date, time },
            tz,
            fields.offset,
            OffsetOption::Reject,
            Disambiguation::Compatible,
            false,
            false,
        )?;
        return Ok(Some(RelativeTo::Zoned(epoch_ns, tz, cal)));
    }
    if !iso_date_within_limits(date) {
        return Err(cx.vm.range_error("relativeTo out of range"));
    }
    Ok(Some(RelativeTo::Plain(date, cal)))
}

/// Converts a property-bag `offset` value via `ToPrimitive(v, string)` (rejecting
/// non-strings with TypeError), then parses it as a UTC offset (RangeError if invalid).
pub fn to_offset_string_prop(cx: &mut JsContext<'_>, v: JsValue) -> JsResult<i64> {
    let prim = cx.to_primitive(v, crate::value::Hint::String)?;
    if !prim.is_string() {
        return Err(cx.vm.type_error("offset must be a string"));
    }
    let s = cx.to_string(prim)?;
    parse_offset_string(&s).map_err(|e| cx.vm.range_error(e))
}

/// Check monthCode syntax now. Calendar validation (including M00) runs after reading year and options.
fn parse_month_code_prop(cx: &mut JsContext<'_>, v: JsValue) -> JsResult<(u8, bool)> {
    let prim = cx.to_primitive(v, crate::value::Hint::String)?;
    if !prim.is_string() {
        return Err(cx.vm.type_error("monthCode must be a string"));
    }
    let s = cx.to_string(prim)?;
    match s.as_bytes() {
        [b'M', tens, units, suffix @ ..]
            if tens.is_ascii_digit() && units.is_ascii_digit() && matches!(suffix, b"" | b"L") =>
        {
            Ok(((tens - b'0') * 10 + (units - b'0'), !suffix.is_empty()))
        }
        _ => Err(cx.vm.range_error("Malformed monthCode")),
    }
}
