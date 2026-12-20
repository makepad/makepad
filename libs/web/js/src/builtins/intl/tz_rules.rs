//! IANA time-zone lookup, offset parsing, and the offset changes of a zone.

use super::tz_data::{REGION_TZS, RULES, TABLES, TZ_ENTRIES};
use crate::builtins::temporal::iso::{
    days_in_month, epoch_days_from_ymd, instant_within_limits, ymd_from_epoch_days, NS_PER_SEC,
};
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TzRecord {
    pub id: &'static str,
    pub primary: &'static str,
    /// Index into `tz_data::TABLES`.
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

/// An offset change: from `at` (seconds since 1970) the clock is `offset` seconds ahead of UTC.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Change {
    pub at: i64,
    pub offset: i32,
    pub daylight: bool,
}

/// A day and time a yearly rule names, in the local time before the change.
#[derive(Clone, Copy, Debug)]
struct RuleDate {
    month: u8,
    day: RuleDay,
    minute: i64,
}

#[derive(Clone, Copy, Debug)]
enum RuleDay {
    Fixed(u8),
    /// The last such weekday of the month.
    Last(u8),
    /// The first such weekday on or after a day.
    From(u8, u8),
}

impl RuleDate {
    fn parse(text: &str) -> Self {
        let mut parts = text.split('/');
        let mut next = || parts.next().unwrap_or("");
        let number = |text: &str| text.parse().unwrap_or(1u8);
        let month = number(next());
        let day = next();
        let day = match (day.strip_suffix('L'), day.split_once('>')) {
            (Some(weekday), _) => RuleDay::Last(number(weekday)),
            (_, Some((weekday, from))) => RuleDay::From(number(weekday), number(from)),
            _ => RuleDay::Fixed(number(day)),
        };
        RuleDate { month, day, minute: next().parse().unwrap_or(0) }
    }

    /// Seconds from 1970 to this date in `year` on the local clock.
    fn in_year(&self, year: i32) -> i64 {
        let start = |day: u8| epoch_days_from_ymd(i64::from(year), i64::from(self.month), i64::from(day));
        let weekday = |days: i64| (days + 4).rem_euclid(7);
        let days = match self.day {
            RuleDay::Fixed(day) => start(day),
            RuleDay::Last(wanted) => {
                let last = start(days_in_month(year, self.month));
                last - (weekday(last) - i64::from(wanted)).rem_euclid(7)
            }
            RuleDay::From(wanted, day) => {
                let first = start(day);
                first + (i64::from(wanted) - weekday(first)).rem_euclid(7)
            }
        };
        days * 86_400 + self.minute * 60
    }
}

/// A yearly pair of changes: to `away`, and back to `home`.
#[derive(Clone, Copy, Debug)]
struct Yearly {
    from: i32,
    away_on: RuleDate,
    home_on: RuleDate,
    away: (i32, bool),
    home: (i32, bool),
}

impl Yearly {
    /// The `n`-th change since the rule began.
    fn change(&self, n: usize) -> Change {
        let year = self.from.saturating_add((n / 2) as i32);
        let (date, before, (offset, daylight)) =
            if n % 2 == 0 { (self.away_on, self.home.0, self.away) } else { (self.home_on, self.away.0, self.home) };
        Change { at: date.in_year(year) - i64::from(before), offset, daylight }
    }
}

/// The offset changes of a zone in order. The first holds from the beginning of time, and a yearly
/// rule may go on after the last.
#[derive(Debug)]
struct Table {
    changes: Vec<Change>,
    rule: Option<Yearly>,
}

impl Table {
    fn parse(text: &str) -> Self {
        // `-240d`, or with seconds `-16:8`.
        let offset = |text: &str| {
            let (text, daylight) = text.strip_suffix('d').map_or((text, false), |text| (text, true));
            let (minutes, seconds) = text.split_once(':').unwrap_or((text, "0"));
            let size = minutes.trim_start_matches('-').parse().unwrap_or(0) * 60 + seconds.parse().unwrap_or(0);
            (if minutes.starts_with('-') { -size } else { size }, daylight)
        };
        let mut items = text.split(' ');
        let first = offset(items.next().unwrap_or("0"));
        let mut table = Table { changes: vec![Change { at: i64::MIN, offset: first.0, daylight: first.1 }], rule: None };
        for item in items {
            let Some((when, to)) = item.split_once('=') else { continue };
            let (offset, daylight) = offset(to);
            let Some((years, rule)) = when.split_once('*') else {
                table.changes.push(Change { at: i64::from_str_radix(when, 36).unwrap_or(0), offset, daylight });
                continue;
            };
            let (from, count) = years.split_once('+').unwrap_or((years, ""));
            let dates = rule.parse().ok().and_then(|at: usize| RULES.get(at)).and_then(|rule| rule.split_once(' '));
            let Some((away_on, home_on)) = dates else { continue };
            let home = table.changes.last().map_or((0, false), |last| (last.offset, last.daylight));
            let yearly = Yearly {
                from: from.parse().unwrap_or(0),
                away_on: RuleDate::parse(away_on),
                home_on: RuleDate::parse(home_on),
                away: (offset, daylight),
                home,
            };
            match count.parse::<usize>() {
                Ok(years) => table.changes.extend((0..years * 2).map(|n| yearly.change(n))),
                Err(_) => table.rule = Some(yearly),
            }
        }
        table
    }

    /// The change at `index`, counting on through the yearly rule.
    fn get(&self, index: usize) -> Option<Change> {
        let after = index.checked_sub(self.changes.len());
        match after {
            None => Some(self.changes[index]),
            Some(n) => self.rule.map(|rule| rule.change(n)),
        }
    }

    /// The index of the change in force at `second`.
    fn index_at(&self, second: i64) -> usize {
        let fixed = self.changes.partition_point(|change| change.at <= second);
        let Some(rule) = self.rule.filter(|rule| fixed == self.changes.len() && second >= rule.change(0).at) else {
            return fixed.max(1) - 1;
        };
        let year = ymd_from_epoch_days(second.div_euclid(86_400)).year;
        let mut n = (i64::from(year) - i64::from(rule.from)).max(0) as usize * 2 + 2;
        while n > 0 && rule.change(n).at > second {
            n -= 1;
        }
        self.changes.len() + n
    }
}

/// The table of a zone, read on first use.
fn table(zone: TzRecord) -> &'static Table {
    static PARSED: OnceLock<Vec<OnceLock<Table>>> = OnceLock::new();
    let tables = PARSED.get_or_init(|| TABLES.iter().map(|_| OnceLock::new()).collect());
    let index = usize::from(zone.base_idx);
    tables[index].get_or_init(|| Table::parse(TABLES[index]))
}

fn second_of(epoch_ns: i128) -> i64 {
    epoch_ns.div_euclid(NS_PER_SEC) as i64
}

/// The offset in seconds at `epoch_ns`, and whether it is daylight time.
pub(crate) fn offset_and_dst_at(rec: TzRecord, epoch_ns: i128) -> (i32, bool) {
    let table = table(rec);
    table.get(table.index_at(second_of(epoch_ns))).map_or((0, false), |change| (change.offset, change.daylight))
}

/// Whether a zone is on daylight time at `epoch_ns`, or was or will be within half a year.
pub(crate) fn uses_daylight_around(rec: TzRecord, epoch_ns: i128) -> bool {
    const HALF_YEAR: i64 = 184 * 86_400;
    let (table, now) = (table(rec), second_of(epoch_ns));
    let index = table.index_at(now);
    let daylight = |index: usize| table.get(index).is_some_and(|change| change.daylight);
    daylight(index)
        || (index > 0 && daylight(index - 1) && table.get(index).is_some_and(|change| now - change.at < HALF_YEAR))
        || (daylight(index + 1) && table.get(index + 1).is_some_and(|change| change.at - now < HALF_YEAR))
}

/// The offset in nanoseconds at `epoch_ns`.
#[inline]
pub(crate) fn offset_ns_at(rec: TzRecord, epoch_ns: i128) -> i64 {
    i64::from(offset_and_dst_at(rec, epoch_ns).0) * NS_PER_SEC as i64
}

/// The changes whose instants lie within a day and a half of a local time, the one in force before
/// them first.
fn changes_near(rec: TzRecord, local_ns: i128) -> impl Iterator<Item = (Change, Option<Change>)> {
    const SPAN: i64 = 36 * 3600;
    let (table, second) = (table(rec), second_of(local_ns));
    (table.index_at(second - SPAN)..=table.index_at(second + SPAN))
        .filter_map(|index| Some((table.get(index)?, table.get(index + 1))))
}

/// The instants, in order, at which the clock of `rec` shows `local_ns` (nanoseconds since
/// 1970-01-01T00:00 on that clock): none when a change skips it, two when one repeats it.
pub(crate) fn possible_instants_for(rec: TzRecord, local_ns: i128) -> Vec<i128> {
    let mut instants = Vec::new();
    for (change, next) in changes_near(rec, local_ns) {
        let instant = local_ns - i128::from(change.offset) * NS_PER_SEC;
        let begins = change.at == i64::MIN || instant >= i128::from(change.at) * NS_PER_SEC;
        if begins && next.is_none_or(|next| instant < i128::from(next.at) * NS_PER_SEC) {
            instants.push(instant);
        }
    }
    instants
}

/// The change that skips the local time `local_ns`, and the offset before it.
fn skipped_by(rec: TzRecord, local_ns: i128) -> Option<(Change, i32)> {
    changes_near(rec, local_ns).find_map(|(before, change)| {
        let change = change?;
        let shows = |offset: i32| (i128::from(change.at) + i128::from(offset)) * NS_PER_SEC;
        (shows(before.offset)..shows(change.offset)).contains(&local_ns).then_some((change, before.offset))
    })
}

/// The next (when `forward`) or previous offset change strictly after or before `epoch_ns`.
pub(crate) fn adjacent_transition(rec: TzRecord, epoch_ns: i128, forward: bool) -> Option<i128> {
    let table = table(rec);
    let mut index = table.index_at(second_of(epoch_ns));
    if forward {
        loop {
            let (now, next) = (table.get(index)?, table.get(index + 1)?);
            let at = i128::from(next.at) * NS_PER_SEC;
            if !instant_within_limits(at) {
                return None;
            }
            if next.offset != now.offset {
                return Some(at);
            }
            index += 1;
        }
    }
    while index > 0 {
        let (before, change) = (table.get(index - 1)?, table.get(index)?);
        let at = i128::from(change.at) * NS_PER_SEC;
        if at < epoch_ns && before.offset != change.offset {
            return instant_within_limits(at).then_some(at);
        }
        index -= 1;
    }
    None
}

/// Resolves wall-clock `local_ns` using Temporal disambiguation (`"compatible"`, `"earlier"`, `"later"`, `"reject"`).
pub(crate) fn disambiguate_local(rec: TzRecord, local_ns: i128, disambig: &str) -> Result<i128, &'static str> {
    let possible = possible_instants_for(rec, local_ns);
    match (&possible[..], disambig) {
        ([only], _) => return Ok(*only),
        ([_, .., last], "later") => return Ok(*last),
        ([_, ..], "reject") => return Err("Ambiguous local time during DST fall-back"),
        ([first, ..], _) => return Ok(*first),
        ([], "reject") => return Err("Non-existent local time during DST spring-forward"),
        ([], _) => {}
    }
    let (before, after) = skipped_by(rec, local_ns)
        .map_or_else(|| { let offset = offset_and_dst_at(rec, local_ns).0; (offset, offset) }, |(change, before)| (before, change.offset));
    // The time as far past the change as it was skipped, or as far before it.
    let offset = if disambig == "earlier" { after } else { before };
    Ok(local_ns - i128::from(offset) * NS_PER_SEC)
}

/// TC39 `GetStartOfDay(tz, isoDate)` for a named IANA time zone.
pub(crate) fn start_of_day_named(rec: TzRecord, midnight_local_ns: i128) -> Result<i128, &'static str> {
    if let Some((change, _)) = skipped_by(rec, midnight_local_ns) {
        return Ok(i128::from(change.at) * NS_PER_SEC);
    }
    disambiguate_local(rec, midnight_local_ns, "compatible")
}
