//! Complete pure-Rust TC39 `Intl.Era-monthcode` / ECMA-402 calendar engine for all 16 calendars:
//! `iso8601`, `gregory`, `buddhist`, `roc`, `japanese`, `coptic`, `ethiopic`, `ethioaa`,
//! `indian`, `persian`, `islamic-civil`, `islamic-tbla`, `islamic-umalqura`, `hebrew`,
//! `chinese`, and `dangi`.

use super::calendars_lunisolar::{
    hebrew_year_for_epoch_day, hebrew_year_layout, islamic_tabular_is_leap,
    islamic_tabular_year_start, lunisolar_year_for_epoch_day, lunisolar_year_layout,
    persian_year_for_epoch_day, persian_year_layout, umalqura_year_for_epoch_day,
    umalqura_year_layout, YearLayout,
};
use super::iso::{
    days_in_month, days_in_year, epoch_days_from_ymd, is_leap_year, ymd_from_epoch_days, IsoDate,
    Overflow, ShowCalendar,
};

macro_rules! calendars {
    ($($(#[$attr:meta])* $id:ident => $name:literal $(| $alias:literal)*,)+) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
        pub enum CalendarId {
            $($(#[$attr])* $id,)+
        }

        impl CalendarId {
            /// `CanonicalizeCalendar` accepts ASCII case variants and CLDR aliases.
            pub fn parse(s: &str) -> Option<Self> {
                if !s.is_ascii() {
                    return None;
                }
                match s.to_ascii_lowercase().as_str() {
                    $($name $(| $alias)* => Some(Self::$id),)+
                    _ => None,
                }
            }

            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$id => $name,)+
                }
            }
        }
    };
}

calendars! {
    #[default]
    Iso8601 => "iso8601",
    Gregory => "gregory",
    Buddhist => "buddhist",
    Roc => "roc",
    Japanese => "japanese",
    Coptic => "coptic",
    Ethiopic => "ethiopic",
    Ethioaa => "ethioaa" | "ethiopic-amete-alem",
    Indian => "indian",
    Persian => "persian",
    IslamicCivil => "islamic-civil" | "islamicc",
    IslamicTbla => "islamic-tbla",
    IslamicUmalqura => "islamic-umalqura",
    Hebrew => "hebrew",
    Chinese => "chinese",
    Dangi => "dangi",
}

impl CalendarId {
    /// True if this calendar supports `era` and `eraYear` fields.
    #[inline]
    pub fn has_eras(self) -> bool {
        !matches!(self, Self::Iso8601 | Self::Chinese | Self::Dangi)
    }

    /// True if this calendar uses Gregorian-like 12 months (`M01..M12`) with ISO reference year 1972.
    #[inline]
    pub fn is_gregorian_like(self) -> bool {
        matches!(self, Self::Iso8601 | Self::Gregory | Self::Buddhist | Self::Roc | Self::Japanese)
    }

    /// Resolves `(era, era_year)` into this calendar's arithmetic `year`, or `None` if `era` is invalid.
    pub fn era_to_year(self, era: &str, era_year: i64) -> Option<i64> {
        match self {
            Self::Iso8601 | Self::Chinese | Self::Dangi => None,
            Self::Gregory => match era {
                "ce" | "ad" => Some(era_year),
                "bce" | "bc" => Some(1i64.saturating_sub(era_year)),
                _ => None,
            },
            Self::Buddhist => match era {
                "be" => Some(era_year),
                _ => None,
            },
            Self::Roc => match era {
                "roc" => Some(era_year),
                "broc" => Some(1i64.saturating_sub(era_year)),
                _ => None,
            },
            Self::Japanese => match era {
                "reiwa" => Some(era_year.saturating_add(2018)),
                "heisei" => Some(era_year.saturating_add(1988)),
                "showa" => Some(era_year.saturating_add(1925)),
                "taisho" => Some(era_year.saturating_add(1911)),
                "meiji" => Some(era_year.saturating_add(1867)),
                "ce" | "ad" => Some(era_year),
                "bce" | "bc" => Some(1i64.saturating_sub(era_year)),
                _ => None,
            },
            Self::Coptic => match era {
                "am" => Some(era_year),
                _ => None,
            },
            Self::Ethiopic => match era {
                "am" => Some(era_year),
                "aa" => Some(era_year.saturating_sub(5500)),
                _ => None,
            },
            Self::Ethioaa => match era {
                "aa" => Some(era_year),
                _ => None,
            },
            Self::Indian => match era {
                "shaka" => Some(era_year),
                _ => None,
            },
            Self::Persian => match era {
                "ap" => Some(era_year),
                _ => None,
            },
            Self::IslamicCivil | Self::IslamicTbla | Self::IslamicUmalqura => match era {
                "ah" => Some(era_year),
                "bh" => Some(1i64.saturating_sub(era_year)),
                _ => None,
            },
            Self::Hebrew => match era {
                "am" => Some(era_year),
                _ => None,
            },
        }
    }

    /// Computes canonical `(era, eraYear)` from arithmetic `year` and ISO date.
    pub fn year_to_era(self, cal_year: i32, iso: IsoDate) -> Option<(&'static str, i32)> {
        match self {
            Self::Iso8601 | Self::Chinese | Self::Dangi => None,
            Self::Gregory => {
                if cal_year >= 1 { Some(("ce", cal_year)) } else { Some(("bce", 1 - cal_year)) }
            }
            Self::Buddhist => Some(("be", cal_year)),
            Self::Roc => {
                if cal_year >= 1 { Some(("roc", cal_year)) } else { Some(("broc", 1 - cal_year)) }
            }
            Self::Japanese => {
                let ymd = (iso.year, iso.month, iso.day);
                if ymd >= (2019, 5, 1) {
                    Some(("reiwa", iso.year - 2018))
                } else if ymd >= (1989, 1, 8) {
                    Some(("heisei", iso.year - 1988))
                } else if ymd >= (1926, 12, 25) {
                    Some(("showa", iso.year - 1925))
                } else if ymd >= (1912, 7, 30) {
                    Some(("taisho", iso.year - 1911))
                } else if ymd >= (1873, 1, 1) {
                    Some(("meiji", iso.year - 1867))
                } else if iso.year >= 1 {
                    Some(("ce", iso.year))
                } else {
                    Some(("bce", 1 - iso.year))
                }
            }
            Self::Coptic | Self::Hebrew => Some(("am", cal_year)),
            Self::Ethiopic => {
                if cal_year >= 1 { Some(("am", cal_year)) } else { Some(("aa", cal_year + 5500)) }
            }
            Self::Ethioaa => Some(("aa", cal_year)),
            Self::Indian => Some(("shaka", cal_year)),
            Self::Persian => Some(("ap", cal_year)),
            Self::IslamicCivil | Self::IslamicTbla | Self::IslamicUmalqura => {
                if cal_year >= 1 { Some(("ah", cal_year)) } else { Some(("bh", 1 - cal_year)) }
            }
        }
    }
}

/// Formats `[u-ca=<cal>]` / `[!u-ca=<cal>]` annotation for `toString`.
pub fn format_cal_annotation(show: ShowCalendar, cal: CalendarId) -> String {
    match show {
        ShowCalendar::Never => String::new(),
        ShowCalendar::Auto => {
            if cal == CalendarId::Iso8601 { String::new() } else { format!("[u-ca={}]", cal.as_str()) }
        }
        ShowCalendar::Always => format!("[u-ca={}]", cal.as_str()),
        ShowCalendar::Critical => format!("[!u-ca={}]", cal.as_str()),
    }
}

/// Complete calendar-projected civil date fields for any `CalendarId`.
#[derive(Clone, Copy, Debug)]
pub struct CalDate {
    pub era: Option<&'static str>,
    pub era_year: Option<i32>,
    pub year: i32,
    pub month: u8,
    pub month_num: u8,
    pub is_leap_month: bool,
    pub day: u8,
    pub day_of_year: u16,
    pub days_in_month: u8,
    pub days_in_year: u16,
    pub months_in_year: u8,
    pub in_leap_year: bool,
}

impl CalDate {
    pub(super) fn fields(self) -> DateFields {
        let mut fields = DateFields::default();
        fields.merge(self);
        fields
    }

    pub(super) fn first_of_month(self, cal: CalendarId) -> Result<IsoDate, CalFieldErr> {
        self.fields().resolve_year_month(cal, Overflow::Constrain)
    }

    pub(super) fn reference_month_day(self, cal: CalendarId) -> Result<IsoDate, CalFieldErr> {
        let mut fields = DateFields::default();
        fields.merge_month_day(self);
        fields.resolve_month_day(cal, Overflow::Constrain)
    }

    pub fn month_code(self) -> String {
        if self.is_leap_month {
            format!("M{:02}L", self.month_num)
        } else {
            format!("M{:02}", self.month_num)
        }
    }
}

/// Fields for CalendarResolveFields. Store the number and leap flag once
/// monthCode syntax has been checked. Calendar validation follows all reads.
#[derive(Default, PartialEq)]
pub(super) struct DateFields {
    pub year: Option<i64>,
    pub era: Option<String>,
    pub era_year: Option<i64>,
    pub month: Option<i64>,
    pub month_code: Option<(u8, bool)>,
    pub day: Option<i64>,
}

/// Validates whether `(month_num, is_leap)` can EVER occur in calendar `cal`.
pub fn is_valid_month_code_for_calendar(cal: CalendarId, num: u8, is_leap: bool) -> bool {
    match cal {
        CalendarId::Coptic | CalendarId::Ethiopic | CalendarId::Ethioaa => !is_leap && (1..=13).contains(&num),
        CalendarId::Hebrew => {
            if is_leap { num == 5 } else { (1..=12).contains(&num) }
        }
        CalendarId::Chinese | CalendarId::Dangi => (1..=12).contains(&num),
        _ => !is_leap && (1..=12).contains(&num),
    }
}

// ============================ Per-calendar year layouts ============================

const COPTIC_EPOCH: i64 = -615_558;
const ETHIOPIC_EPOCH: i64 = -716_367;
const ISLAMIC_CIVIL_EPOCH: i64 = -492_148;
const ISLAMIC_TBLA_EPOCH: i64 = -492_149;

fn gregorian_layout(iso_year: i64) -> YearLayout {
    let start_day = epoch_days_from_ymd(iso_year, 1, 1);
    let y = iso_year.rem_euclid(400) as i32;
    let leap = is_leap_year(y);
    let mut lens = [0u8; 13];
    lens[..12].copy_from_slice(&[31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]);
    YearLayout {
        start_day,
        months_in_year: 12,
        leap_month: None,
        month_lens: lens,
        days_in_year: if leap { 366 } else { 365 },
    }
}

fn coptic_ethiopic_layout(year: i64, epoch: i64) -> YearLayout {
    let start_day = epoch + 365 * (year - 1) + year.div_euclid(4);
    let leap = year.rem_euclid(4) == 3;
    let lens = [30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, if leap { 6 } else { 5 }];
    YearLayout {
        start_day,
        months_in_year: 13,
        leap_month: None,
        month_lens: lens,
        days_in_year: if leap { 366 } else { 365 },
    }
}

fn indian_layout(year: i64) -> YearLayout {
    let gy = year + 78;
    let leap = is_leap_year(gy.rem_euclid(400) as i32);
    let start_day = epoch_days_from_ymd(gy, 3, if leap { 21 } else { 22 });
    let mut lens = [0u8; 13];
    lens[..12].copy_from_slice(&[if leap { 31 } else { 30 }, 31, 31, 31, 31, 31, 30, 30, 30, 30, 30, 30]);
    YearLayout {
        start_day,
        months_in_year: 12,
        leap_month: None,
        month_lens: lens,
        days_in_year: if leap { 366 } else { 365 },
    }
}

fn islamic_tabular_layout(year: i64, epoch: i64) -> YearLayout {
    let start_day = islamic_tabular_year_start(year, epoch);
    let leap = islamic_tabular_is_leap(year);
    let mut lens = [0u8; 13];
    for m in 0..12 {
        lens[m] = if m % 2 == 0 || (m == 11 && leap) { 30 } else { 29 };
    }
    YearLayout {
        start_day,
        months_in_year: 12,
        leap_month: None,
        month_lens: lens,
        days_in_year: if leap { 355 } else { 354 },
    }
}

pub(crate) fn year_layout(cal: CalendarId, cal_year: i64) -> YearLayout {
    match cal {
        CalendarId::Iso8601 | CalendarId::Gregory | CalendarId::Japanese => gregorian_layout(cal_year),
        CalendarId::Buddhist => gregorian_layout(cal_year - 543),
        CalendarId::Roc => gregorian_layout(cal_year + 1911),
        CalendarId::Coptic => coptic_ethiopic_layout(cal_year, COPTIC_EPOCH),
        CalendarId::Ethiopic => coptic_ethiopic_layout(cal_year, ETHIOPIC_EPOCH),
        CalendarId::Ethioaa => coptic_ethiopic_layout(cal_year - 5500, ETHIOPIC_EPOCH),
        CalendarId::Indian => indian_layout(cal_year),
        CalendarId::Persian => persian_year_layout(cal_year),
        CalendarId::IslamicCivil => islamic_tabular_layout(cal_year, ISLAMIC_CIVIL_EPOCH),
        CalendarId::IslamicTbla => islamic_tabular_layout(cal_year, ISLAMIC_TBLA_EPOCH),
        CalendarId::IslamicUmalqura => umalqura_year_layout(cal_year),
        CalendarId::Hebrew => hebrew_year_layout(cal_year),
        CalendarId::Chinese => lunisolar_year_layout(cal_year, false),
        CalendarId::Dangi => lunisolar_year_layout(cal_year, true),
    }
}

fn year_for_epoch_day(cal: CalendarId, ed: i64) -> i64 {
    let iso = ymd_from_epoch_days(ed);
    match cal {
        CalendarId::Iso8601 | CalendarId::Gregory | CalendarId::Japanese => iso.year as i64,
        CalendarId::Buddhist => iso.year as i64 + 543,
        CalendarId::Roc => iso.year as i64 - 1911,
        CalendarId::Coptic => {
            let mut y = ((ed - COPTIC_EPOCH) * 4).div_euclid(1461) + 1;
            while coptic_ethiopic_layout(y + 1, COPTIC_EPOCH).start_day <= ed { y += 1; }
            while coptic_ethiopic_layout(y, COPTIC_EPOCH).start_day > ed { y -= 1; }
            y
        }
        CalendarId::Ethiopic => {
            let mut y = ((ed - ETHIOPIC_EPOCH) * 4).div_euclid(1461) + 1;
            while coptic_ethiopic_layout(y + 1, ETHIOPIC_EPOCH).start_day <= ed { y += 1; }
            while coptic_ethiopic_layout(y, ETHIOPIC_EPOCH).start_day > ed { y -= 1; }
            y
        }
        CalendarId::Ethioaa => year_for_epoch_day(CalendarId::Ethiopic, ed) + 5500,
        CalendarId::Indian => {
            let mut y = iso.year as i64 - 78;
            if indian_layout(y).start_day > ed { y -= 1; }
            y
        }
        CalendarId::Persian => persian_year_for_epoch_day(ed),
        CalendarId::IslamicCivil => {
            let mut y = ((ed - ISLAMIC_CIVIL_EPOCH) * 30).div_euclid(10631) + 1;
            while islamic_tabular_year_start(y + 1, ISLAMIC_CIVIL_EPOCH) <= ed { y += 1; }
            while islamic_tabular_year_start(y, ISLAMIC_CIVIL_EPOCH) > ed { y -= 1; }
            y
        }
        CalendarId::IslamicTbla => {
            let mut y = ((ed - ISLAMIC_TBLA_EPOCH) * 30).div_euclid(10631) + 1;
            while islamic_tabular_year_start(y + 1, ISLAMIC_TBLA_EPOCH) <= ed { y += 1; }
            while islamic_tabular_year_start(y, ISLAMIC_TBLA_EPOCH) > ed { y -= 1; }
            y
        }
        CalendarId::IslamicUmalqura => umalqura_year_for_epoch_day(ed),
        CalendarId::Hebrew => hebrew_year_for_epoch_day(ed),
        CalendarId::Chinese => lunisolar_year_for_epoch_day(ed, false),
        CalendarId::Dangi => lunisolar_year_for_epoch_day(ed, true),
    }
}

/// Projects an `IsoDate` into calendar `cal` (`CalendarISOToDate`).
pub fn iso_to_cal(cal: CalendarId, iso: IsoDate) -> CalDate {
    if cal.is_gregorian_like() {
        let cal_year = match cal {
            CalendarId::Buddhist => iso.year + 543,
            CalendarId::Roc => iso.year - 1911,
            _ => iso.year,
        };
        let era_pair = cal.year_to_era(cal_year, iso);
        let doy = (epoch_days_from_ymd(iso.year as i64, iso.month as i64, iso.day as i64)
            - epoch_days_from_ymd(iso.year as i64, 1, 1)
            + 1) as u16;
        return CalDate {
            era: era_pair.map(|p| p.0),
            era_year: era_pair.map(|p| p.1),
            year: cal_year,
            month: iso.month,
            month_num: iso.month,
            is_leap_month: false,
            day: iso.day,
            day_of_year: doy,
            days_in_month: days_in_month(iso.year, iso.month),
            days_in_year: days_in_year(iso.year),
            months_in_year: 12,
            in_leap_year: is_leap_year(iso.year),
        };
    }

    let ed = epoch_days_from_ymd(iso.year as i64, iso.month as i64, iso.day as i64);
    let y = year_for_epoch_day(cal, ed);
    let layout = year_layout(cal, y);
    let mut rem = (ed - layout.start_day) as u16;
    let day_of_year = rem + 1;
    let mut ordinal = 1u8;
    for i in 0..(layout.months_in_year as usize) {
        let ml = layout.month_lens[i] as u16;
        if rem < ml || i + 1 == layout.months_in_year as usize {
            ordinal = (i + 1) as u8;
            break;
        }
        rem -= ml;
    }
    let day = (rem + 1) as u8;
    let (month_num, is_leap_month) = layout.month_code_of_ordinal(ordinal);
    let in_leap_year = match cal {
        CalendarId::Coptic | CalendarId::Ethiopic | CalendarId::Ethioaa
        | CalendarId::Indian | CalendarId::Persian => layout.days_in_year == 366,
        CalendarId::IslamicCivil | CalendarId::IslamicTbla | CalendarId::IslamicUmalqura => {
            layout.days_in_year == 355
        }
        CalendarId::Hebrew | CalendarId::Chinese | CalendarId::Dangi => layout.months_in_year == 13,
        _ => false,
    };
    let era_pair = cal.year_to_era(y as i32, iso);
    CalDate {
        era: era_pair.map(|p| p.0),
        era_year: era_pair.map(|p| p.1),
        year: y as i32,
        month: ordinal,
        month_num,
        is_leap_month,
        day,
        day_of_year,
        days_in_month: layout.month_lens[(ordinal - 1) as usize],
        days_in_year: layout.days_in_year,
        months_in_year: layout.months_in_year,
        in_leap_year,
    }
}

/// Converts an ordinal month and day in a resolved year to ISO, regulating the day.
pub(super) fn cal_ymd_to_iso(layout: &YearLayout, ordinal_month: u8, day: i64, overflow: Overflow) -> Result<IsoDate, &'static str> {
    if ordinal_month < 1 || ordinal_month > layout.months_in_year {
        return Err("Calendar month out of range");
    }
    let dim = layout.month_lens[(ordinal_month - 1) as usize] as i64;
    let eff_day = match overflow {
        Overflow::Reject => {
            if day < 1 || day > dim {
                return Err("Calendar day out of range");
            }
            day
        }
        Overflow::Constrain => day.clamp(1, dim),
    };
    let mut offset = eff_day - 1;
    for i in 0..((ordinal_month - 1) as usize) {
        offset += layout.month_lens[i] as i64;
    }
    let ed = layout.start_day + offset;
    if !(-100_000_040..=100_000_040).contains(&ed) {
        return Err("Calendar date out of ISO range");
    }
    Ok(ymd_from_epoch_days(ed))
}

/// Resolves month/monthCode to the year layout and its 1-based ordinal month.
pub(super) fn resolve_month_for_year(
    cal: CalendarId,
    cal_year: i64,
    m_num: Option<i64>,
    m_code: Option<(u8, bool)>,
    overflow: Overflow,
) -> Result<(YearLayout, u8), &'static str> {
    if !(-1_000_000..=1_000_000).contains(&cal_year) {
        return Err("Calendar year out of range");
    }
    let layout = year_layout(cal, cal_year);
    if let Some((mc_num, mc_leap)) = m_code {
        if !is_valid_month_code_for_calendar(cal, mc_num, mc_leap) {
            return Err("Invalid monthCode for calendar");
        }
        let ord = match layout.ordinal_of_month_code(mc_num, mc_leap) {
            Some(o) => o,
            None => {
                // Leap month `MxxL` in a non-leap year!
                if overflow == Overflow::Reject {
                    return Err("Leap month does not exist in this year");
                }
                // Constrain: Hebrew M05L -> M06 (Adar), Chinese/Dangi MxxL -> Mxx!
                let fallback_num = if cal == CalendarId::Hebrew { 6 } else { mc_num };
                layout.ordinal_of_month_code(fallback_num, false).ok_or("Invalid monthCode")?
            }
        };
        if let Some(n) = m_num {
            if n != ord as i64 {
                return Err("month and monthCode conflict");
            }
        }
        return Ok((layout, ord));
    }
    let n = m_num.ok_or("Missing month or monthCode")?;
    let count = layout.months_in_year as i64;
    if overflow == Overflow::Reject && !(1..=count).contains(&n) {
        return Err("Calendar month out of range");
    }
    Ok((layout, n.clamp(1, count) as u8))
}

/// Error kind for `CalendarResolveFields` (spec distinguishes `TypeError` for missing fields vs `RangeError` for invalid/conflicting values).
#[derive(Clone, Copy, Debug)]
pub enum CalFieldErr {
    Type(&'static str),
    Range(&'static str),
}

impl DateFields {
    /// CalendarMergeFields replaces month/monthCode and year/era/eraYear as groups.
    pub fn merge(&mut self, current: CalDate) {
        if self.year.is_none() && self.era.is_none() && self.era_year.is_none() {
            self.year = Some(current.year as i64);
        }
        self.merge_month_day(current);
    }

    /// PlainMonthDay has no year to contribute.
    pub fn merge_month_day(&mut self, current: CalDate) {
        if self.month.is_none() && self.month_code.is_none() {
            self.month_code = Some((current.month_num, current.is_leap_month));
        }
        self.day.get_or_insert(current.day as i64);
    }

    fn check_era(&self, cal: CalendarId) -> Result<(), CalFieldErr> {
        if cal.has_eras() && self.era.is_some() != self.era_year.is_some() {
            return Err(CalFieldErr::Type("era and eraYear must both be present or both absent"));
        }
        Ok(())
    }

    /// Resolves year/era/eraYear into an arithmetic year.
    fn resolve_year(&self, cal: CalendarId) -> Result<i64, CalFieldErr> {
        if cal.has_eras() {
            self.check_era(cal)?;
            if let (Some(era), Some(year)) = (self.era.as_deref(), self.era_year) {
                let from_era = cal.era_to_year(era, year).ok_or(CalFieldErr::Range("Invalid era for calendar"))?;
                if self.year.is_some_and(|y| y != from_era) {
                    return Err(CalFieldErr::Range("Conflicting year and era/eraYear"));
                }
                return Ok(from_era);
            }
            return self.year.ok_or(CalFieldErr::Type("Missing required year or era/eraYear"));
        }
        self.year.ok_or(CalFieldErr::Type("Missing required year"))
    }

    fn check_month(&self, cal: CalendarId, has_year: bool) -> Result<(), CalFieldErr> {
        if self.month.is_none() && self.month_code.is_none() {
            return Err(CalFieldErr::Type("Missing required month or monthCode"));
        }
        // On non-ISO calendars, numeric month requires year (or era+eraYear).
        if self.month.is_some() && cal != CalendarId::Iso8601 && !has_year {
            return Err(CalFieldErr::Type("year or era/eraYear required when month is specified"));
        }
        if matches!(self.month_code, Some((0, _))) {
            return Err(CalFieldErr::Range("Invalid monthCode"));
        }
        Ok(())
    }

    fn resolve_month(&self, cal: CalendarId, year: i64, overflow: Overflow) -> Result<(YearLayout, u8), CalFieldErr> {
        resolve_month_for_year(cal, year, self.month, self.month_code, overflow).map_err(CalFieldErr::Range)
    }

    /// CalendarDateFromFields for PlainDate, PlainDateTime and ZonedDateTime.
    pub fn resolve(&self, cal: CalendarId, overflow: Overflow) -> Result<IsoDate, CalFieldErr> {
        let year = self.resolve_year(cal)?;
        let day = self.day.ok_or(CalFieldErr::Type("Missing required day field"))?;
        self.check_month(cal, true)?;
        let (layout, ord) = self.resolve_month(cal, year, overflow)?;
        cal_ymd_to_iso(&layout, ord, day, overflow).map_err(CalFieldErr::Range)
    }

    /// CalendarYearMonthFromFields for PlainYearMonth.
    pub fn resolve_year_month(&self, cal: CalendarId, overflow: Overflow) -> Result<IsoDate, CalFieldErr> {
        let year = self.resolve_year(cal)?;
        self.check_month(cal, true)?;
        let (layout, ord) = self.resolve_month(cal, year, overflow)?;
        cal_ymd_to_iso(&layout, ord, 1, Overflow::Constrain).map_err(CalFieldErr::Range)
    }

    /// CalendarMonthDayFromFields for PlainMonthDay.
    pub fn resolve_month_day(&self, cal: CalendarId, overflow: Overflow) -> Result<IsoDate, CalFieldErr> {
        self.check_era(cal)?;
        let day = self.day.ok_or(CalFieldErr::Type("Missing required day field"))?;
        let has_year = self.year.is_some() || (cal.has_eras() && self.era.is_some());
        self.check_month(cal, has_year)?;
        let ((num, leap), max_day) = if has_year {
            let raw_year = self.resolve_year(cal)?;
            let year = if cal == CalendarId::Iso8601 {
                // For ISO-8601 PlainMonthDay, year is used solely to check Feb 29 leap-year overflow.
                raw_year.rem_euclid(400) + 1600
            } else {
                if !(-280_000..=280_000).contains(&raw_year) {
                    return Err(CalFieldErr::Range("Calendar year out of range"));
                }
                raw_year
            };
            let (layout, ord) = self.resolve_month(cal, year, overflow)?;
            (layout.month_code_of_ordinal(ord), layout.month_lens[(ord - 1) as usize])
        } else if cal == CalendarId::Iso8601 {
            let (layout, ord) = self.resolve_month(cal, 1972, overflow)?;
            ((ord, false), layout.month_lens[(ord - 1) as usize])
        } else {
            let (num, leap) = self.month_code.ok_or(CalFieldErr::Type("Missing required month or monthCode"))?;
            if !is_valid_month_code_for_calendar(cal, num, leap) {
                return Err(CalFieldErr::Range("Invalid monthCode for calendar"));
            }
            ((num, leap), max_days_in_month_code(cal, num, leap))
        };
        let constrained = day.clamp(1, max_day as i64);
        if overflow == Overflow::Reject && day != constrained {
            return Err(CalFieldErr::Range("Day out of range"));
        }
        // Map to the canonical reference ISO date (<= 1972-12-31).
        find_reference_iso_date(cal, num, leap, constrained as u8, overflow).map_err(CalFieldErr::Range)
    }
}

fn max_days_in_month_code(cal: CalendarId, num: u8, is_leap: bool) -> u8 {
    match cal {
        CalendarId::Iso8601 | CalendarId::Gregory | CalendarId::Buddhist | CalendarId::Roc | CalendarId::Japanese => {
            days_in_month(1972, num)
        }
        CalendarId::Coptic | CalendarId::Ethiopic | CalendarId::Ethioaa => if num == 13 { 6 } else { 30 },
        CalendarId::Indian | CalendarId::Persian => if num <= 6 { 31 } else { 30 },
        CalendarId::Hebrew => match (num, is_leap) {
            (1 | 2 | 3 | 5 | 7 | 9 | 11, false) | (5, true) => 30,
            _ => 29,
        },
        CalendarId::IslamicCivil | CalendarId::IslamicTbla => {
            if num % 2 == 1 || num == 12 { 30 } else { 29 }
        }
        CalendarId::IslamicUmalqura | CalendarId::Chinese | CalendarId::Dangi => 30,
    }
}

fn find_reference_iso_date(
    cal: CalendarId,
    mc_num: u8,
    mc_leap: bool,
    day: u8,
    overflow: Overflow,
) -> Result<IsoDate, &'static str> {
    if cal.is_gregorian_like() {
        return Ok(IsoDate { year: 1972, month: mc_num, day });
    }
    let dec31_1972 = epoch_days_from_ymd(1972, 12, 31);
    let start_y = year_for_epoch_day(cal, dec31_1972);
    let check_year = |y: i64, max_ed: i64| -> Option<IsoDate> {
        let layout = year_layout(cal, y);
        let ord = layout.ordinal_of_month_code(mc_num, mc_leap)?;
        let dim = layout.month_lens[(ord - 1) as usize];
        if day > dim {
            return None;
        }
        let mut off = (day - 1) as i64;
        for i in 0..((ord - 1) as usize) {
            off += layout.month_lens[i] as i64;
        }
        let ed = layout.start_day + off;
        (ed <= max_ed).then(|| ymd_from_epoch_days(ed))
    };
    // Search backward from 1972 down to ~1900 (latest date <= 1972-12-31).
    let max_back = if matches!(cal, CalendarId::Chinese | CalendarId::Dangi) { 73 } else { 120 };
    for back in 0..max_back {
        if let Some(d) = check_year(start_y - back, dec31_1972) {
            return Ok(d);
        }
    }
    // For Chinese/Dangi rare leap months absent in 1900..=1972 (e.g. M09L, M10L, M11L),
    // search forward 1973..=2050 per TC39 Intl.Era-monthcode spec.
    if matches!(cal, CalendarId::Chinese | CalendarId::Dangi) {
        let max_ed = epoch_days_from_ymd(2050, 12, 31);
        for fwd in 1..=78 {
            if let Some(d) = check_year(start_y + fwd, max_ed) {
                return Ok(d);
            }
        }
        // Leap month / leap-month day 30 does not occur in reference window:
        // constrain `MxxL` -> `Mxx`, or reject if Overflow::Reject.
        if mc_leap && overflow == Overflow::Constrain {
            return find_reference_iso_date(cal, mc_num, false, day, Overflow::Constrain);
        }
    }
    Err("No matching reference date found for PlainMonthDay")
}

pub use super::calendars_arith::{add_cal_date_time, cal_date_add, cal_date_add_raw, cal_date_until};
