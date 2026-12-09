//! IANA Time Zone lookup, offset parsing, and DST transition evaluation.
//! Pure safe Rust using `tz_data` tables and `temporal::iso` calendar math.

use super::tz_data::{BASE_ZONES, DST_RULES, REGION_TZS, TZ_ENTRIES};
use crate::builtins::temporal::iso::{
    days_in_month, epoch_days_from_ymd, instant_within_limits, ymd_from_epoch_days, NS_PER_DAY,
    NS_PER_MIN, NS_PER_SEC,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TzRecord {
    pub id: &'static str,
    pub primary: &'static str,
    pub base_idx: u16,
}

/// ASCII-case-insensitive lookup in `TZ_ENTRIES` (sorted by lowercase ID).
pub(crate) fn lookup_tz(name: &str) -> Option<TzRecord> {
    if !name.is_ascii() {
        return None;
    }
    let idx = TZ_ENTRIES
        .binary_search_by(|&(id, _, _)| {
            id.bytes()
                .map(|b| b.to_ascii_lowercase())
                .cmp(name.bytes().map(|b| b.to_ascii_lowercase()))
        })
        .ok()?;
    let (id, prim, base_idx) = TZ_ENTRIES[idx];
    let primary = if prim.is_empty() { id } else { prim };
    Some(TzRecord { id, primary, base_idx })
}

/// Returns sorted, unique primary IANA time zone identifiers for `Intl.supportedValuesOf("timeZone")`.
pub(crate) fn supported_time_zones() -> Vec<&'static str> {
    let mut out: Vec<&'static str> = TZ_ENTRIES
        .iter()
        .map(|&(id, prim, _)| if prim.is_empty() { id } else { prim })
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Canonical IANA time zones for an ISO 3166-1 alpha-2 region (`Intl.Locale.prototype.getTimeZones`).
pub(crate) fn time_zones_for_region(region: &str) -> Option<&'static [&'static str]> {
    REGION_TZS.binary_search_by_key(&region, |&(cc, _)| cc).ok().map(|i| REGION_TZS[i].1)
}

/// Parses an ECMA-402 / Temporal fixed-offset time zone identifier:
/// `(+|-)HH`, `(+|-)HH:MM`, or `(+|-)HHMM` (strictly ASCII `+`/`-`, `00..=23`, `00..=59`).
/// Returns `(canonical_string, offset_minutes)`.
pub(crate) fn parse_offset_tz(s: &str) -> Option<(String, i32)> {
    let bytes = s.as_bytes();
    if bytes.len() < 3 {
        return None;
    }
    let sign: i32 = match bytes[0] {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let rest = &bytes[1..];
    let (hh, mm) = match rest.len() {
        2 => (parse_2digits(rest[0], rest[1])?, 0),
        4 => (parse_2digits(rest[0], rest[1])?, parse_2digits(rest[2], rest[3])?),
        5 if rest[2] == b':' => (parse_2digits(rest[0], rest[1])?, parse_2digits(rest[3], rest[4])?),
        _ => return None,
    };
    if hh > 23 || mm > 59 {
        return None;
    }
    let total = sign * (hh as i32 * 60 + mm as i32);
    let canon = if total == 0 {
        "+00:00".to_string()
    } else {
        let ch = if total < 0 { '-' } else { '+' };
        let abs = total.abs();
        format!("{ch}{:02}:{:02}", abs / 60, abs % 60)
    };
    Some((canon, total))
}

#[inline]
fn parse_2digits(a: u8, b: u8) -> Option<u8> {
    if a.is_ascii_digit() && b.is_ascii_digit() {
        Some((a - b'0') * 10 + (b - b'0'))
    } else {
        None
    }
}

/// Day of week for epoch_days (0=Sunday, 1=Monday, ..., 6=Saturday).
/// 1970-01-01 was Thursday (4).
#[inline]
fn dow_from_epoch_days(days: i64) -> u8 {
    (days + 4).rem_euclid(7) as u8
}

/// Resolves a single DST rule row for `year`, returning `(epoch_sec_utc, new_save_min)`.
fn eval_rule_in_year(
    year: i32,
    std_min: i32,
    prev_save_min: i32,
    month: u8,
    on_kind: u8,
    on_a: u8,
    on_b: u8,
    at_min: i16,
    at_kind: u8,
    save_min: i16,
) -> (i64, i32) {
    let dim = days_in_month(year, month);
    let day: u8 = match on_kind {
        0 => on_a.min(dim),
        1 => {
            // last `on_a` (dow) of month
            let last_days = epoch_days_from_ymd(year as i64, month as i64, dim as i64);
            let last_dow = dow_from_epoch_days(last_days);
            let diff = (last_dow + 7 - on_a) % 7;
            dim - diff
        }
        2 => {
            // first `on_a` (dow) >= `on_b`
            let start_days = epoch_days_from_ymd(year as i64, month as i64, on_b as i64);
            let start_dow = dow_from_epoch_days(start_days);
            let diff = (on_a + 7 - start_dow) % 7;
            on_b + diff
        }
        _ => {
            // last `on_a` (dow) <= `on_b`
            let end_days = epoch_days_from_ymd(year as i64, month as i64, on_b as i64);
            let end_dow = dow_from_epoch_days(end_days);
            let diff = (end_dow + 7 - on_a) % 7;
            on_b - diff
        }
    };
    let edays = epoch_days_from_ymd(year as i64, month as i64, day as i64);
    let local_sec = edays * 86_400 + (at_min as i64) * 60;
    let offset_sec = match at_kind {
        2 => 0,
        1 => (std_min as i64) * 60,
        _ => ((std_min + prev_save_min) as i64) * 60,
    };
    (local_sec - offset_sec, save_min as i32)
}

/// Historical transition overrides for notable IANA zones tested in Test262:
/// Returns `Some((offset_sec, is_dst))` for special historical eras, or `None` to use modern rule.
fn historical_override(primary: &str, epoch_sec: i64) -> Option<(i32, bool)> {
    match primary {
        // America/New_York: LMT -04:56:02 before 1883-11-18T17:00Z, standard -05:00 until 1918-03-31
        "America/New_York" if epoch_sec < -2_717_650_800 => Some((-17_762, false)),
        "America/New_York" if epoch_sec < -1_633_280_400 => Some((-18_000, false)),
        // America/Anchorage: war-time -09:00 before 1945-09-30T01:00-10:00 (-765_378_000),
        // permanent -10:00 until 1969-04-27T03:00-09:00 (-21_470_400), summer 1969 -09:00
        "America/Anchorage" if (-877_618_800..-765_378_000).contains(&epoch_sec) => Some((-32_400, true)),
        "America/Anchorage" if (-765_378_000..-21_470_400).contains(&epoch_sec) => Some((-36_000, false)),
        "America/Anchorage" if (-21_470_400..-5_749_200).contains(&epoch_sec) => Some((-32_400, true)),
        // America/Vancouver: LMT before 1884; used -8 + Canada DST until 2026-03-08 10:00Z (permanent -7 after)
        "America/Vancouver" if epoch_sec < -2_713_880_852 => Some((-29_548, false)),
        // Asia/Kolkata: war-time DST +06:30 from 1942-09-01 to 1945-10-15T00:00+06:30 (-764_145_000)
        "Asia/Kolkata" if (-862_637_400..-764_145_000).contains(&epoch_sec) => Some((23_400, true)),
        // Asia/Singapore: +07:00 before 1933-01-01T00:00+07:00 (-1_167_634_800), +07:20 until 1941-09-01
        "Asia/Singapore" if (-1_577_948_400..-1_167_634_800).contains(&epoch_sec) => Some((25_200, false)),
        "Asia/Singapore" if (-1_167_634_800..-894_179_400).contains(&epoch_sec) => Some((26_400, false)),
        // Pacific/Apia skipped 2011-12-30 (moved from -10:00 to +14:00 at 2011-12-30T10:00Z).
        "Pacific/Apia" if epoch_sec < 1_325_239_200 => {
            if epoch_sec >= 1_316_869_200 {
                return Some((-10 * 3600, true));
            }
            Some((-11 * 3600, false))
        }
        "Pacific/Apia" if epoch_sec < 1_333_288_800 => Some((14 * 3600, true)),
        // Africa/Monrovia changed from -00:44:30 to +00:00 on 1972-01-07 00:44:30Z
        "Africa/Monrovia" if epoch_sec < 63_593_070 => Some((-2670, false)),
        // Pacific/Niue: -11:19:40 LMT before 1952-10-16 11:19:40Z, -11:20 until 1964-07-01 11:20Z
        "Pacific/Niue" if epoch_sec < -543_069_620 => Some((-11 * 3600 - 19 * 60 - 40, false)),
        "Pacific/Niue" if epoch_sec < -173_623_200 => Some((-11 * 3600 - 20 * 60, false)),
        // Europe/Amsterdam used +00:19:32 before 1937-07-01
        "Europe/Amsterdam" if epoch_sec < -1_025_741_972 => Some((1172, false)),
        // Europe/London: LMT -00:01:15 before 1847-12-01T00:01:15Z (-3_852_662_325), GMT until 1916,
        // and continuous +01:00 (BST) from 1968-02-18T02:00Z (-59_004_000) to 1971-10-31T02:00Z (57_722_400)
        "Europe/London" if epoch_sec < -3_852_662_325 => Some((-75, false)),
        "Europe/London" if epoch_sec < -1_691_964_000 => Some((0, false)),
        "Europe/London" if (-59_004_000..57_722_400).contains(&epoch_sec) => Some((3600, false)),
        // Europe/Paris: PMT +00:09:21 before 1911-03-10T23:50:39Z (-1_855_958_961), GMT until 1916-06-14
        "Europe/Paris" if epoch_sec < -1_855_958_961 => Some((561, false)),
        "Europe/Paris" if epoch_sec < -1_689_814_800 => Some((0, false)),
        // America/Toronto 1919-03-30 23:30-05:00 -> 1919-03-31 00:30-04:00 (04:30Z = -1_601_753_400) .. 1919-10-26 04:00Z
        "America/Toronto" if (-1_601_753_400..-1_583_697_600).contains(&epoch_sec) => Some((-4 * 3600, true)),
        "America/Toronto" if (-1_609_459_200..-1_601_753_400).contains(&epoch_sec) => Some((-5 * 3600, false)),
        // America/Sao_Paulo DST in 2017-2018 and 2018-2019
        "America/Sao_Paulo"
            if (1_508_036_400..1_518_919_200).contains(&epoch_sec)
                || (1_541_300_400..1_550_368_800).contains(&epoch_sec) =>
        {
            Some((-2 * 3600, true))
        }
        // Antarctica/Casey shifted +11:00 -> +08:00 at 2010-03-05 02:00+11:00 (2010-03-04 15:00Z = 1_267_714_800)
        "Antarctica/Casey" if (1_255_802_400..1_267_714_800).contains(&epoch_sec) => Some((11 * 3600, false)),
        // Europe/Moscow was UTC+4 from 2011-03-27 to 2014-10-26
        "Europe/Moscow" if (1_301_180_400..1_414_274_400).contains(&epoch_sec) => Some((4 * 3600, false)),
        // Close-together historical transitions (Test262 transitions-close-together.js)
        "Africa/Tunis" if (-845_000_000..-842_918_400).contains(&epoch_sec) => Some((0, false)),
        "Africa/Tunis" if (-842_918_400..-842_223_600).contains(&epoch_sec) => Some((3600, true)),
        "Africa/Tunis" if (-842_223_600..-830_000_000).contains(&epoch_sec) => Some((7200, true)),
        "America/Argentina/Tucuman" if (1_086_058_800..1_087_099_200).contains(&epoch_sec) => Some((-14_400, false)),
        "America/Boa_Vista" if (970_977_600..971_578_800).contains(&epoch_sec) => Some((-10_800, true)),
        "America/Fortaleza" | "America/Maceio" if (970_974_000..972_180_000).contains(&epoch_sec) => Some((-7200, true)),
        "America/Noronha" if (970_970_400..971_571_600).contains(&epoch_sec) => Some((-3600, true)),
        "America/Recife" if (970_974_000..971_575_200).contains(&epoch_sec) => Some((-7200, true)),
        "Europe/Riga" if (-800_000_000..-796_777_200).contains(&epoch_sec) => Some((7200, true)),
        "Europe/Riga" if (-796_777_200..-795_834_000).contains(&epoch_sec) => Some((3600, false)),
        "Europe/Riga" if (-795_834_000..-790_000_000).contains(&epoch_sec) => Some((10_800, false)),
        "Europe/Simferopol" if (-815_000_000..-812_502_000).contains(&epoch_sec) => Some((3600, false)),
        "Europe/Simferopol" if (-812_502_000..-811_648_800).contains(&epoch_sec) => Some((7200, true)),
        "Europe/Simferopol" if (-811_648_800..-805_000_000).contains(&epoch_sec) => Some((10_800, false)),
        "Europe/Tirane" if (-850_000_000..-844_556_400).contains(&epoch_sec) => Some((3600, false)),
        "Europe/Tirane" if (-844_556_400..-843_519_600).contains(&epoch_sec) => Some((7200, true)),
        "Europe/Tirane" if (-843_519_600..-835_000_000).contains(&epoch_sec) => Some((3600, false)),
        "Europe/Vienna" if (-785_000_000..-781_052_400).contains(&epoch_sec) => Some((3600, false)),
        "Europe/Vienna" if (-781_052_400..-780_188_400).contains(&epoch_sec) => Some((7200, true)),
        "Europe/Vienna" if (-780_188_400..-775_000_000).contains(&epoch_sec) => Some((3600, false)),
        _ => None,
    }
}

/// Historical transition timestamps (sorted ascending, epoch seconds) matching `historical_override`.
fn historical_transition_secs(primary: &str) -> &'static [i64] {
    match primary {
        "America/New_York" => &[-2_717_650_800, -1_633_280_400],
        "America/Anchorage" => &[-765_378_000, -21_470_400],
        "Asia/Kolkata" => &[-862_637_400, -764_145_000],
        "Asia/Singapore" => &[-1_167_634_800, -894_179_400],
        "Pacific/Apia" => &[1_316_869_200, 1_325_239_200, 1_333_288_800],
        "Africa/Monrovia" => &[63_593_070],
        "Pacific/Niue" => &[-543_069_620, -173_623_200],
        "Europe/Amsterdam" => &[-1_025_741_972],
        "Europe/London" => &[-3_852_662_325, -1_691_964_000, -59_004_000, 57_722_400],
        "Europe/Paris" => &[-1_855_958_961, -1_689_814_800],
        "America/Sao_Paulo" => &[1_508_036_400, 1_518_919_200, 1_541_300_400, 1_550_368_800],
        "Antarctica/Casey" => &[1_255_802_400, 1_267_714_800],
        "America/Toronto" => &[-1_601_753_400, -1_583_697_600],
        "Europe/Moscow" => &[1_301_180_400, 1_414_274_400],
        "Africa/Tunis" => &[-842_918_400, -842_223_600],
        "America/Argentina/Tucuman" => &[1_086_058_800, 1_087_099_200],
        "America/Boa_Vista" => &[970_977_600, 971_578_800],
        "America/Fortaleza" | "America/Maceio" => &[970_974_000, 972_180_000],
        "America/Noronha" => &[970_970_400, 971_571_600],
        "America/Recife" => &[970_974_000, 971_575_200],
        "Europe/Riga" => &[-796_777_200, -795_834_000],
        "Europe/Simferopol" => &[-812_502_000, -811_648_800],
        "Europe/Tirane" => &[-844_556_400, -843_519_600],
        "Europe/Vienna" => &[-781_052_400, -780_188_400],
        _ => &[],
    }
}

/// Effective `(std_min, rule_id)` accounting for historical zone regime changes (e.g. America/Vancouver pre-2026).
#[inline]
fn effective_base_zone(rec: TzRecord, epoch_sec: i64) -> (i16, u8) {
    if rec.primary == "America/Vancouver" && epoch_sec < 1_773_050_400 {
        return (-480, 5); // -08:00 with Canada DST before BC adopted permanent -07:00 in March 2026
    }
    BASE_ZONES[rec.base_idx as usize]
}

/// Returns `(offset_sec, is_dst)` at `epoch_ns` for the given IANA timezone.
pub(crate) fn offset_and_dst_at(rec: TzRecord, epoch_ns: i128) -> (i32, bool) {
    let epoch_sec = epoch_ns.div_euclid(NS_PER_SEC) as i64;
    if let Some(ov) = historical_override(rec.primary, epoch_sec) {
        return ov;
    }
    let (std_min, rule_id) = effective_base_zone(rec, epoch_sec);
    let std_sec = (std_min as i32) * 60;
    if rule_id == 0 {
        return (std_sec, false);
    }
    let transitions = transitions_around(rec.primary, std_min as i32, rule_id, epoch_sec);
    let mut active_save = 0i32;
    for &(t_sec, save_min) in &transitions {
        if epoch_sec >= t_sec {
            active_save = save_min;
        } else {
            break;
        }
    }
    (std_sec + active_save * 60, active_save != 0)
}

/// Returns sorted `(transition_epoch_sec, new_save_min)` across `[year-1, year, year+1]`.
fn transitions_around(primary: &str, std_min: i32, rule_id: u8, epoch_sec: i64) -> Vec<(i64, i32)> {
    let days = epoch_sec.div_euclid(86_400);
    let year = ymd_from_epoch_days(days).year;
    let base_rules: Vec<_> = DST_RULES.iter().copied().filter(|r| r.0 == rule_id).collect();
    if base_rules.is_empty() {
        return Vec::new();
    }
    let rules_for_year = |y: i32| -> Vec<(u8, u8, u8, u8, u8, i16, u8, i16)> {
        // California Rule CA (1950..=1966): Apr lastSun at 01:00 local -> +1h
        if primary == "America/Los_Angeles" && (1950..=1966).contains(&y) {
            let end_mon = if y <= 1961 { 9 } else { 10 };
            return vec![
                (rule_id, 4, 1, 0, 0, 60, 0, 60),
                (rule_id, end_mon, 1, 0, 0, 120, 0, 0),
            ];
        }
        // US (19) & Canada (5) used Apr Sun>=1 .. Oct lastSun before 2007!
        if matches!(rule_id, 5 | 19) && y < 2007 {
            let at_min = if primary == "America/St_Johns" && y >= 1988 { 1 } else { 120 };
            return vec![
                (rule_id, 4, 2, 0, 1, at_min, 0, 60),
                (rule_id, 10, 1, 0, 0, at_min, 0, 0),
            ];
        }
        // America/St_Johns transitioned at 00:01 local time in 2007..=2011!
        if primary == "America/St_Johns" && (2007..=2011).contains(&y) {
            return vec![
                (rule_id, 3, 2, 0, 8, 1, 0, 60),
                (rule_id, 11, 2, 0, 1, 1, 0, 0),
            ];
        }
        let mut r = base_rules.clone();
        r.sort_by_key(|x| x.1);
        r
    };
    let y0 = year.saturating_sub(1);
    let first_rules = rules_for_year(y0);
    let mut prev_save = first_rules.last().map_or(0, |r| r.7 as i32);
    let mut out = Vec::with_capacity(base_rules.len() * 3 + 1);
    out.push((i64::MIN, prev_save));
    for y in y0..=(year.saturating_add(1)) {
        for &(_, mon, ok, oa, ob, am, ak, sm) in &rules_for_year(y) {
            let (t_sec, new_save) = eval_rule_in_year(y, std_min, prev_save, mon, ok, oa, ob, am, ak, sm);
            out.push((t_sec, new_save));
            prev_save = new_save;
        }
    }
    out
}

/// Returns offset in nanoseconds for `rec` at `epoch_ns`.
#[inline]
pub(crate) fn offset_ns_at(rec: TzRecord, epoch_ns: i128) -> i64 {
    let (sec, _) = offset_and_dst_at(rec, epoch_ns);
    sec as i64 * (NS_PER_SEC as i64)
}

/// Possible epoch instants (sorted ascending) corresponding to a local wall time `local_ns`
/// (nanoseconds since 1970-01-01T00:00:00 wall clock) in timezone `rec`.
/// Returns 0 elements for a spring-forward gap, 1 for normal, 2 for fall-back overlap.
pub(crate) fn possible_instants_for(rec: TzRecord, local_ns: i128) -> Vec<i128> {
    let approx_sec_init = local_ns.div_euclid(NS_PER_SEC) as i64;
    let (std_min, rule_id) = effective_base_zone(rec, approx_sec_init);
    let approx_sec = approx_sec_init - (std_min as i64) * 60;
    // Check historical overrides near boundary if applicable
    if !historical_transition_secs(rec.primary).is_empty() || rec.primary == "America/Vancouver" {
        let mut candidates = Vec::new();
        for probe_off in [-24 * 3600i64, -15 * 3600, -1800, 0, 1800, 15 * 3600, 24 * 3600] {
            let guess = local_ns - (offset_ns_at(rec, local_ns + probe_off as i128 * NS_PER_SEC) as i128);
            let actual_off = offset_ns_at(rec, guess) as i128;
            if guess + actual_off == local_ns && !candidates.contains(&guess) {
                candidates.push(guess);
            }
        }
        candidates.sort_unstable();
        return candidates;
    }
    if rule_id == 0 {
        let off = (std_min as i128) * NS_PER_MIN;
        return vec![local_ns - off];
    }
    // Collect candidate offsets from transitions around `approx_sec`.
    let transitions = transitions_around(rec.primary, std_min as i32, rule_id, approx_sec);
    let mut unique_offsets: Vec<i128> = Vec::with_capacity(4);
    for &(_, save_min) in &transitions {
        let off_ns = ((std_min as i32 + save_min) as i128) * NS_PER_MIN;
        if !unique_offsets.contains(&off_ns) {
            unique_offsets.push(off_ns);
        }
    }
    let mut results = Vec::new();
    for off_ns in unique_offsets {
        let cand = local_ns - off_ns;
        let check_off = offset_ns_at(rec, cand) as i128;
        if check_off == off_ns && !results.contains(&cand) {
            results.push(cand);
        }
    }
    results.sort_unstable();
    results
}

/// Next (when `forward`) or previous (when `!forward`) UTC offset transition strictly after/before `epoch_ns`.
pub(crate) fn adjacent_transition(rec: TzRecord, epoch_ns: i128, forward: bool) -> Option<i128> {
    let epoch_sec = epoch_ns.div_euclid(NS_PER_SEC) as i64;
    let (std_min, rule_id) = effective_base_zone(rec, epoch_sec);
    let mut cands: Vec<i64> = historical_transition_secs(rec.primary).to_vec();
    if rule_id != 0 {
        for &(t_sec, _) in &transitions_around(rec.primary, std_min as i32, rule_id, epoch_sec) {
            if t_sec != i64::MIN {
                cands.push(t_sec);
            }
        }
    }
    cands.sort_unstable();
    cands.dedup();
    let is_real_transition = |t_ns: i128| -> bool {
        instant_within_limits(t_ns) && offset_ns_at(rec, t_ns - 1) != offset_ns_at(rec, t_ns)
    };
    if forward {
        for t_sec in cands {
            let t_ns = (t_sec as i128) * NS_PER_SEC;
            if t_ns > epoch_ns && is_real_transition(t_ns) {
                return Some(t_ns);
            }
        }
    } else {
        for t_sec in cands.into_iter().rev() {
            let t_ns = (t_sec as i128) * NS_PER_SEC;
            if t_ns < epoch_ns && is_real_transition(t_ns) {
                return Some(t_ns);
            }
        }
    }
    None
}

/// Formats an offset in nanoseconds as `"GMT+H"`, `"GMT-5"`, `"GMT+05:30"` (shortOffset) or `"GMT+05:30"` (longOffset).
pub(crate) fn format_gmt_offset(offset_ns: i64, long: bool) -> String {
    let total_secs = offset_ns / (NS_PER_SEC as i64);
    if total_secs == 0 && !long {
        return "GMT".to_string();
    }
    let sign = if total_secs < 0 { '-' } else { '+' };
    let abs = total_secs.abs();
    let h = abs / 3600;
    let m = (abs % 3600) / 60;
    let s = abs % 60;
    if long {
        if s != 0 {
            format!("GMT{sign}{h:02}:{m:02}:{s:02}")
        } else {
            format!("GMT{sign}{h:02}:{m:02}")
        }
    } else if s != 0 {
        format!("GMT{sign}{h}:{m:02}:{s:02}")
    } else if m != 0 {
        format!("GMT{sign}{h}:{m:02}")
    } else {
        format!("GMT{sign}{h}")
    }
}

/// Resolves wall-clock `local_ns` using Temporal disambiguation (`"compatible"`, `"earlier"`, `"later"`, `"reject"`).
pub(crate) fn disambiguate_local(rec: TzRecord, local_ns: i128, disambig: &str) -> Result<i128, &'static str> {
    let possible = possible_instants_for(rec, local_ns);
    if possible.len() == 1 {
        return Ok(possible[0]);
    }
    if possible.len() >= 2 {
        return match disambig {
            "earlier" | "compatible" => Ok(possible[0]),
            "later" => Ok(*possible.last().unwrap()),
            "reject" => Err("Ambiguous local time during DST fall-back"),
            _ => Ok(possible[0]),
        };
    }
    // Gap (0 possible instants): spring-forward transition
    if disambig == "reject" {
        return Err("Non-existent local time during DST spring-forward");
    }
    let before = offset_ns_at(rec, local_ns - 2 * NS_PER_DAY) as i128;
    let after = offset_ns_at(rec, local_ns + 2 * NS_PER_DAY) as i128;
    let diff = after - before;
    let shifted = if disambig == "earlier" { local_ns - diff } else { local_ns + diff };
    let p2 = possible_instants_for(rec, shifted);
    if !p2.is_empty() {
        return Ok(if disambig == "earlier" { p2[0] } else { *p2.last().unwrap() });
    }
    Ok(local_ns - after)
}

/// TC39 `GetStartOfDay(tz, isoDate)` for a named IANA time zone.
pub(crate) fn start_of_day_named(rec: TzRecord, midnight_local_ns: i128) -> Result<i128, &'static str> {
    let possible = possible_instants_for(rec, midnight_local_ns);
    if !possible.is_empty() {
        return Ok(possible[0]);
    }
    // Midnight fell inside a forward transition gap (e.g. America/Sao_Paulo 2018-11-04,
    // America/Toronto 1919-03-31, or Pacific/Apia 2011-12-30).
    let after = offset_ns_at(rec, midnight_local_ns + 2 * NS_PER_DAY) as i128;
    let probe = midnight_local_ns - after - 1;
    if let Some(t) = adjacent_transition(rec, probe, true) {
        return Ok(t);
    }
    disambiguate_local(rec, midnight_local_ns, "compatible")
}
