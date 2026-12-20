//! What a locale calls a time zone: a name zones share, the zone's own, its place, or its offset.

use super::data::transliterate_digits;
use super::datetime::ResolvedTz;
use super::locale_tag::ParsedLocale;
use super::locales::Locale;
use super::tz_data::{METAZONES, ZONE_NAMES};
use super::tz_rules::{lookup_tz, offset_and_dst_at, uses_daylight_around, TzRecord};
use crate::builtins::temporal::iso::NS_PER_SEC;

/// Who reads a zone name: the tables of a locale, its digits and its region.
pub(crate) struct Reader<'a> {
    pub tables: &'static Locale,
    pub numbering_system: &'a str,
    pub data_locale: &'a str,
}

/// What `ZONE_NAMES` says about a primary zone.
struct Zone {
    region: &'static str,
    /// The region's name stands for the zone.
    by_region: bool,
    /// It does beside a shared name too.
    by_region_beside: bool,
    spans: &'static str,
}

impl Zone {
    fn find(primary: &str) -> Option<Self> {
        let (_, region, spans) = ZONE_NAMES[ZONE_NAMES.binary_search_by_key(&primary, |row| row.0).ok()?];
        let code = region.trim_end_matches(['*', '!']);
        Some(Zone { region: code, by_region: code != region, by_region_beside: region.ends_with('*'), spans })
    }

    /// The index in `METAZONES` of the name the zone shares at `second`. Names begin in 1970.
    fn metazone(&self, second: i64) -> Option<usize> {
        if second < 0 {
            return None;
        }
        let mut found = "";
        for span in self.spans.split(' ') {
            let (name, from) = span.split_once('@').unwrap_or((span, ""));
            if i64::from_str_radix(from, 36).is_ok_and(|from| from > second) {
                break;
            }
            found = name;
        }
        found.parse().ok()
    }
}

impl Reader<'_> {
    fn row(&self, key: &str) -> Option<&'static str> {
        self.tables.zone(key)
    }

    /// The offset as `GMT+5:30`, or in full as `GMT+05:30`.
    fn offset(&self, offset: i32, long: bool) -> String {
        let mut fields = self.row("gmt").unwrap_or("GMT||+|-|:|2|1").split('|');
        let mut next = || fields.next();
        let (prefix, suffix) = (next().unwrap_or("GMT"), next().unwrap_or(""));
        let (plus, minus, separator) = (next().unwrap_or("+"), next().unwrap_or("-"), next().unwrap_or(":"));
        let mut width = || next().and_then(|digits| digits.parse().ok()).unwrap_or(1);
        let (long_width, short_width): (usize, usize) = (width(), width());
        // Right-to-left text closes a negative offset with marks of its own.
        let (negative_long, negative_short) = (next().unwrap_or(suffix), next().unwrap_or(suffix));
        let size = offset.unsigned_abs();
        let (hours, minutes, seconds) = (size / 3600, size / 60 % 60, size % 60);
        let width = if long { long_width } else { short_width };
        let mut digits = format!("{hours:0width$}");
        let with_minutes = long || minutes != 0 || seconds != 0;
        if with_minutes {
            digits += &format!("{separator}{minutes:02}");
        }
        if seconds != 0 {
            digits += &format!("{separator}{seconds:02}");
        }
        let digits = transliterate_digits(&digits, self.numbering_system);
        let (sign, suffix) = match (offset < 0, with_minutes) {
            (false, _) => (plus, suffix),
            (true, true) => (minus, negative_long),
            (true, false) => (minus, negative_short),
        };
        format!("{prefix}{sign}{digits}{suffix}")
    }

    /// The city a zone is named for.
    fn city(&self, primary: &str) -> String {
        self.row(&format!("@{primary}")).map_or_else(
            || primary.rsplit('/').next().unwrap_or(primary).replace('_', " "),
            String::from,
        )
    }

    fn region_name(&self, region: &str) -> String {
        self.tables.name(&format!("r:{region}")).unwrap_or(region).into()
    }

    /// The zone a shared name stands for in the region of the reader.
    fn standing_for(&self, metazone: usize) -> &'static str {
        let (_, everywhere, regional) = METAZONES[metazone];
        if regional.is_empty() {
            return everywhere;
        }
        let region = ParsedLocale::parse(self.data_locale).and_then(|tag| tag.maximize().region).unwrap_or_default();
        regional.iter().find(|(code, _)| *code == region).map_or(everywhere, |row| row.1)
    }

    /// The name of `zone` at `epoch_ns` in a `timeZoneName` style.
    pub(crate) fn zone_name(&self, zone: &ResolvedTz, style: &str, epoch_ns: i128) -> String {
        let long = matches!(style, "long" | "longGeneric" | "longOffset");
        let (rec, offset, daylight) = match zone {
            ResolvedTz::Named(rec) => {
                let (offset, daylight) = offset_and_dst_at(*rec, epoch_ns);
                (Some(*rec), offset, daylight)
            }
            ResolvedTz::Offset(minutes) => (None, minutes * 60, false),
        };
        if style.ends_with("Offset") {
            return self.offset(offset, long);
        }
        // Long then short names, each standard, daylight, generic.
        let base = if long { 0 } else { 3 };
        let field = |row: Option<&'static str>, at: usize| {
            row.and_then(|row| row.split('|').nth(at)).filter(|name| !name.is_empty())
        };
        let Some(rec) = rec else {
            let greenwich = self.row("%Greenwich_Mean").filter(|_| offset == 0);
            return field(greenwich, base).map_or_else(|| self.offset(offset, long), String::from);
        };
        let name = if style.ends_with("Generic") {
            self.generic_name(rec, base, (offset, daylight), epoch_ns)
        } else {
            let shared = Zone::find(rec.primary).and_then(|zone| zone.metazone(second(epoch_ns)));
            let at = base + usize::from(daylight);
            field(self.row(&format!("%{}", rec.primary)), at)
                .or_else(|| field(shared.and_then(|m| self.row(&format!("%{}", METAZONES[m].0))), at))
                .map(String::from)
        };
        name.unwrap_or_else(|| self.offset(offset, long))
    }

    /// The name that serves standard and daylight time alike, or the zone's place.
    fn generic_name(&self, rec: TzRecord, base: usize, now: (i32, bool), epoch_ns: i128) -> Option<String> {
        let zone = Zone::find(rec.primary)?;
        let place = |by_region: bool| if by_region { self.region_name(zone.region) } else { self.city(rec.primary) };
        if let Some(metazone) = zone.metazone(second(epoch_ns)) {
            let shared = self.row(&format!("%{}", METAZONES[metazone].0)).unwrap_or("");
            let own = self.row(&format!("%{}", rec.primary)).unwrap_or("");
            let field = |row: &'static str, at: usize| row.split('|').nth(at).filter(|name| !name.is_empty());
            let generic = field(shared, base + 2);
            // Without daylight time the standard name says as much.
            if !uses_daylight_around(rec, epoch_ns) {
                let standard = field(own, base).or_else(|| field(shared, base));
                if let Some(name) = standard.filter(|name| generic.is_none_or(|generic| generic.to_lowercase() != name.to_lowercase())) {
                    return Some(name.into());
                }
            }
            if let Some(generic) = generic {
                let stands = self.standing_for(metazone);
                let same = stands == rec.primary || stands.is_empty() || lookup_tz(stands).is_none_or(|stands_rec| {
                    let at_stands = offset_and_dst_at(stands_rec, epoch_ns).0;
                    let same_clock = epoch_ns + i128::from(now.0 - at_stands) * NS_PER_SEC;
                    offset_and_dst_at(stands_rec, same_clock) == now
                });
                if same {
                    return Some(generic.into());
                }
                let regional = METAZONES[metazone].2.iter().any(|(code, id)| *code == zone.region && *id == rec.primary);
                let beside = self.row("beside").unwrap_or("{1} ({0})");
                return Some(beside.replace("{1}", generic).replace("{0}", &place(zone.by_region_beside || regional)));
            }
        }
        if zone.region.is_empty() {
            return None;
        }
        Some(self.row("place").unwrap_or("{0}").replace("{0}", &place(zone.by_region)))
    }
}

fn second(epoch_ns: i128) -> i64 {
    epoch_ns.div_euclid(NS_PER_SEC) as i64
}
