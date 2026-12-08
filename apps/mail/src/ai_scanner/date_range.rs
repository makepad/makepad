//! The dates a scan is held to: read from what the person types, sent to
//! Gmail as a search clause, and enforced exactly on every message here.
use makepad_civil_time::{self as ct, Day};

/// Inclusive calendar date bounds, either or both open. Both open is "All Time".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanDateRange {
    /// The first day, from 00:00:00 UTC.
    pub from_day: Option<Day>,
    /// The last day, to 23:59:59 UTC.
    pub to_day: Option<Day>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DateRangePreset {
    AllTime,
    Year(i32),
    Last90Days,
    Custom,
}

const SECS_PER_DAY: i64 = 86_400;
/// Years a range may name. Gmail holds nothing older, and a typing slip
/// (`20233`) is caught.
const YEARS: std::ops::RangeInclusive<i32> = 1970..=9999;

fn valid_year(year: i32) -> Result<i32, String> {
    if YEARS.contains(&year) {
        Ok(year)
    } else {
        Err(format!("{year} is not a year mail can be from"))
    }
}

/// `YYYY-MM-DD` as a day that exists, in a year a range may name.
fn iso_day(text: &str) -> Result<Day, String> {
    let day = ct::parse_iso(text.trim()).ok_or_else(|| format!("\"{}\" is not a date (write YYYY-MM-DD)", text.trim()))?;
    // A day that does not exist (2023-02-29) must not roll over into March.
    if ct::format_iso(day) != text.trim() {
        return Err(format!("\"{}\" is not a day of the calendar", text.trim()));
    }
    valid_year(ct::year_of(day))?;
    Ok(day)
}

fn year_of(text: &str) -> Option<i32> {
    (text.len() == 4 && text.bytes().all(|b| b.is_ascii_digit())).then(|| text.parse().ok()).flatten()
}

fn month_of(text: &str) -> Option<u32> {
    let text = text.trim_end_matches('.');
    (text.len() >= 3)
        .then(|| ct::MONTH_NAMES.iter().position(|name| name.to_ascii_lowercase().starts_with(text)))
        .flatten()
        .map(|index| index as u32 + 1)
}

fn quarter_of(text: &str) -> Option<u32> {
    match text {
        "q1" => Some(1),
        "q2" => Some(2),
        "q3" => Some(3),
        "q4" => Some(4),
        _ => None,
    }
}

impl ScanDateRange {
    pub const ALL_TIME: Self = Self { from_day: None, to_day: None };

    pub fn is_all_time(self) -> bool {
        self.from_day.is_none() && self.to_day.is_none()
    }

    fn bounded(from_day: Option<Day>, to_day: Option<Day>) -> Result<Self, String> {
        match (from_day, to_day) {
            (Some(from), Some(to)) if from > to => {
                Err(format!("The range ends ({}) before it starts ({})", ct::format_iso(to), ct::format_iso(from)))
            }
            _ => Ok(Self { from_day, to_day }),
        }
    }

    fn year(year: i32) -> Result<Self, String> {
        let year = valid_year(year)?;
        Ok(Self { from_day: Some(ct::from_ymd(year, 1, 1)), to_day: Some(ct::from_ymd(year, 12, 31)) })
    }

    fn months(year: i32, first: u32, count: u32) -> Result<Self, String> {
        let year = valid_year(year)?;
        let last = first + count - 1;
        Ok(Self {
            from_day: Some(ct::from_ymd(year, first, 1)),
            to_day: Some(ct::from_ymd(year, last, ct::days_in_month(year, last))),
        })
    }

    /// From two optional ISO dates (`""` is open). The first may not be after the last.
    pub fn from_iso_bounds(from: &str, to: &str) -> Result<Self, String> {
        let bound = |text: &str| if text.trim().is_empty() { Ok(None) } else { iso_day(text).map(Some) };
        Self::bounded(bound(from)?, bound(to)?)
    }

    /// What a person types for a range:
    /// - `""`, `all`, `all time`, `anytime`
    /// - `2023`, `all of 2023`, `year 2023`, `in 2023`, `full year 2023`
    /// - `2023 Q1`, `Q1 2023`, `2023-Q4`
    /// - `2023-06`, `June 2023`, `Jun 2023`
    /// - `last 30 days`, `last 90 days`, `last 365 days` (ending `today`)
    /// - `2023-01-01..2023-12-31`, `2023-01-01 to 2023-12-31`, `from 2023-01-01 to 2023-06-30`
    /// - `after 2023-01-01`, `since 2023-01-01` (from that day on)
    /// - `before 2024-01-01` (up to the day before)
    pub fn parse_shorthand(input: &str, today: Day) -> Result<Self, String> {
        let text = input.trim().to_lowercase();
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if matches!(text.as_str(), "" | "all" | "all time" | "alltime" | "anytime" | "any time" | "everything") {
            return Ok(Self::ALL_TIME);
        }
        let unknown = || format!("\"{}\" is not a date range. Try \"2023\", \"2023 Q1\", \"June 2023\" or \"2023-01-01 to 2023-06-30\".", input.trim());
        if let Some((from, to)) = text.split_once("..").or_else(|| text.split_once(" to ")) {
            let from = from.trim().strip_prefix("from ").unwrap_or(from);
            return Self::from_iso_bounds(from, to);
        }
        if let Some(day) = text.strip_prefix("after ").or_else(|| text.strip_prefix("since ")).or_else(|| text.strip_prefix("from ")) {
            return Self::bounded(Some(iso_day(day)?), None);
        }
        if let Some(day) = text.strip_prefix("before ").or_else(|| text.strip_prefix("until ")) {
            return Self::bounded(None, Some(ct::add_days(iso_day(day)?, -1)));
        }
        if let Some(days) = text.strip_prefix("last ").and_then(|rest| rest.strip_suffix(" days")) {
            let days: i32 = days.parse().ok().filter(|days| (1..=36_500).contains(days)).ok_or_else(unknown)?;
            return Ok(Self { from_day: Some(ct::add_days(today, 1 - days)), to_day: Some(today) });
        }
        let rest = ["all of ", "full year ", "year ", "in "].iter().find_map(|prefix| text.strip_prefix(prefix)).unwrap_or(&text);
        if let Some(year) = year_of(rest) {
            return Self::year(year);
        }
        // `2023-06`, `2023-q4`, `2023 q1`, `q1 2023`, `june 2023`.
        let parts: Vec<&str> = rest.split([' ', '-']).filter(|part| !part.is_empty()).collect();
        if let [a, b] = parts[..] {
            let (year, other) = match (year_of(a), year_of(b)) {
                (Some(year), _) => (year, b),
                (None, Some(year)) => (year, a),
                _ => return Err(unknown()),
            };
            if let Some(quarter) = quarter_of(other) {
                return Self::months(year, quarter * 3 - 2, 3);
            }
            if let Some(month) = month_of(other) {
                return Self::months(year, month, 1);
            }
            // The numeric month only after its year: `2023-06`, never `06 2023`.
            if year_of(a).is_some() && rest.contains('-') && other.len() == 2 {
                if let Some(month) = other.parse::<u32>().ok().filter(|month| (1..=12).contains(month)) {
                    return Self::months(year, month, 1);
                }
            }
            return Err(unknown());
        }
        // One day stands for itself.
        if rest.len() == 10 {
            let day = iso_day(rest)?;
            return Ok(Self { from_day: Some(day), to_day: Some(day) });
        }
        Err(unknown())
    }

    pub fn from_preset(preset: DateRangePreset, today: Day) -> Self {
        match preset {
            DateRangePreset::AllTime | DateRangePreset::Custom => Self::ALL_TIME,
            DateRangePreset::Year(year) => Self::year(year).unwrap_or(Self::ALL_TIME),
            DateRangePreset::Last90Days => Self { from_day: Some(ct::add_days(today, -89)), to_day: Some(today) },
        }
    }

    /// The range in UTC seconds, `[start, end)`.
    pub fn epoch_bounds(self) -> (Option<i64>, Option<i64>) {
        let start = self.from_day.map(|day| day as i64 * SECS_PER_DAY);
        let end_excl = self.to_day.map(|day| (day as i64 + 1) * SECS_PER_DAY);
        (start, end_excl)
    }

    /// Whether a message of this date is in the range, exactly.
    pub fn contains_unix(self, date_unix: i64) -> bool {
        let (start, end_excl) = self.epoch_bounds();
        start.is_none_or(|start| date_unix >= start) && end_excl.is_none_or(|end| date_unix < end)
    }

    /// The Gmail search clause that cuts the listing to this range, a day
    /// wider on each side: Gmail rounds dates in a timezone of its own, and
    /// no message of the first or last day may be lost to that. `None` for
    /// all time. For 2023: `after:1672444800 before:1704153600`.
    pub fn gmail_query_clause(self) -> Option<String> {
        let (start, end_excl) = self.epoch_bounds();
        let mut parts = Vec::new();
        if let Some(start) = start {
            parts.push(format!("after:{}", start.saturating_sub(SECS_PER_DAY)));
        }
        if let Some(end) = end_excl {
            parts.push(format!("before:{}", end.saturating_add(SECS_PER_DAY)));
        }
        (!parts.is_empty()).then(|| parts.join(" "))
    }

    /// The two dates as they are stored: `""` when open, else `YYYY-MM-DD`.
    pub fn to_iso_strings(self) -> (String, String) {
        let iso = |day: Option<Day>| day.map(ct::format_iso).unwrap_or_default();
        (iso(self.from_day), iso(self.to_day))
    }

    /// A short label: `All Time`, `2023`, `2023 Q1`, `2023-06`, or the two dates.
    pub fn badge_label(self) -> String {
        match (self.from_day, self.to_day) {
            (None, None) => "All Time".to_owned(),
            (Some(from), None) => format!("Since {}", ct::format_iso(from)),
            (None, Some(to)) => format!("Until {}", ct::format_iso(to)),
            (Some(from), Some(to)) => {
                let ((year, first, day), (to_year, last, _)) = (ct::to_ymd(from), ct::to_ymd(to));
                let whole_months = day == 1 && year == to_year && to == ct::month_end(to);
                match (whole_months, first, last) {
                    (true, 1, 12) => year.to_string(),
                    (true, 1 | 4 | 7 | 10, _) if last == first + 2 => format!("{year} Q{}", first / 3 + 1),
                    (true, _, _) if first == last => format!("{year}-{first:02}"),
                    _ => format!("{} .. {}", ct::format_iso(from), ct::format_iso(to)),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(from: &str, to: &str) -> ScanDateRange {
        ScanDateRange::from_iso_bounds(from, to).unwrap()
    }

    #[test]
    fn parses_shorthands_quarters_months_and_relative() {
        let today = ct::from_ymd(2024, 3, 10);
        let parse = |text: &str| ScanDateRange::parse_shorthand(text, today);
        for (text, from, to) in [
            ("all of 2023", "2023-01-01", "2023-12-31"),
            ("2023", "2023-01-01", "2023-12-31"),
            ("  Year 2023 ", "2023-01-01", "2023-12-31"),
            ("in 2023", "2023-01-01", "2023-12-31"),
            ("Full year 2023", "2023-01-01", "2023-12-31"),
            ("2024-02", "2024-02-01", "2024-02-29"),
            ("2023-02", "2023-02-01", "2023-02-28"),
            ("June 2023", "2023-06-01", "2023-06-30"),
            ("Jun 2023", "2023-06-01", "2023-06-30"),
            ("2023 Q4", "2023-10-01", "2023-12-31"),
            ("Q1 2023", "2023-01-01", "2023-03-31"),
            ("2023-Q2", "2023-04-01", "2023-06-30"),
            ("last 90 days", "2023-12-12", "2024-03-10"),
            ("last 30 days", "2024-02-10", "2024-03-10"),
            ("last 365 days", "2023-03-12", "2024-03-10"),
            ("2023-01-01 to 2023-06-30", "2023-01-01", "2023-06-30"),
            ("2023-01-01..2023-12-31", "2023-01-01", "2023-12-31"),
            ("from 2023-01-01 to 2023-06-30", "2023-01-01", "2023-06-30"),
            ("after 2023-01-01", "2023-01-01", ""),
            ("since 2023-01-01", "2023-01-01", ""),
            ("before 2024-01-01", "", "2023-12-31"),
            ("2023-05-14", "2023-05-14", "2023-05-14"),
        ] {
            assert_eq!(parse(text), Ok(range(from, to)), "{text:?}");
        }
        for text in ["", "all", "All Time", "anytime"] {
            assert_eq!(parse(text), Ok(ScanDateRange::ALL_TIME), "{text:?}");
        }
        for text in [
            "2024-01-01..2023-01-01",
            "2023-02-29",
            "2023-02-29 to 2023-03-01",
            "2023-13",
            "Q5 2023",
            "20233",
            "last 0 days",
            "next week",
            "after tomorrow",
            "06 2023",
        ] {
            assert!(parse(text).is_err(), "{text:?} is no range");
        }
        assert!(ScanDateRange::from_iso_bounds("2023-06-01", "2023-05-31").is_err());

        // What Gmail is asked is a day wider on each side; what is kept is exact.
        let year = parse("all of 2023").unwrap();
        assert_eq!(year.epoch_bounds(), (Some(1_672_531_200), Some(1_704_067_200)));
        assert_eq!(year.gmail_query_clause().as_deref(), Some("after:1672444800 before:1704153600"));
        for (unix, inside) in [(1_672_531_199, false), (1_672_531_200, true), (1_704_067_199, true), (1_704_067_200, false)] {
            assert_eq!(year.contains_unix(unix), inside, "{unix}");
        }
        assert_eq!(parse("since 2023-01-01").unwrap().gmail_query_clause().as_deref(), Some("after:1672444800"));
        assert_eq!(parse("before 2024-01-01").unwrap().gmail_query_clause().as_deref(), Some("before:1704153600"));
        assert!(ScanDateRange::ALL_TIME.gmail_query_clause().is_none() && ScanDateRange::ALL_TIME.contains_unix(0));
        assert!(ScanDateRange::ALL_TIME.is_all_time() && !year.is_all_time());

        // Stored and read back, and named for a badge.
        assert_eq!(year.to_iso_strings(), ("2023-01-01".to_owned(), "2023-12-31".to_owned()));
        assert_eq!(ScanDateRange::ALL_TIME.to_iso_strings(), (String::new(), String::new()));
        for (text, label) in [
            ("", "All Time"),
            ("2023", "2023"),
            ("2023 Q1", "2023 Q1"),
            ("Q4 2023", "2023 Q4"),
            ("2024-02", "2024-02"),
            ("2023-01-01 to 2023-06-30", "2023-01-01 .. 2023-06-30"),
            ("2023-01-15 to 2023-12-31", "2023-01-15 .. 2023-12-31"),
            ("since 2023-01-01", "Since 2023-01-01"),
            ("before 2024-01-01", "Until 2023-12-31"),
        ] {
            let parsed = parse(text).unwrap();
            assert_eq!(parsed.badge_label(), label, "{text:?}");
            let (from, to) = parsed.to_iso_strings();
            assert_eq!(ScanDateRange::from_iso_bounds(&from, &to), Ok(parsed), "{text:?} survives being stored");
        }
        assert_eq!(ScanDateRange::from_preset(DateRangePreset::Year(2022), today), range("2022-01-01", "2022-12-31"));
        assert_eq!(ScanDateRange::from_preset(DateRangePreset::Last90Days, today), parse("last 90 days").unwrap());
        assert_eq!(ScanDateRange::from_preset(DateRangePreset::AllTime, today), ScanDateRange::ALL_TIME);
    }
}
