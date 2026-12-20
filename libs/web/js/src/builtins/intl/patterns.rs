//! Finds a locale's date and time pattern for a set of fields.
//!
//! Patterns use the CLDR field letters, with other text quoted where it has letters. A locale table
//! keeps them by skeleton (the fields in the order `G y M E d B h H m s S z`, each repeated to its
//! width) and only where the rules here do not lead to them. The halves of a range pattern stand in
//! braces, and its key ends in `/` and the largest field that differs. Rows of a calendar other than
//! the Gregorian one start with its name and a colon, those most other calendars share with `other:`.
//!
//! Both ends of a range take the hour as wide as the locale usually has it. `key@` is the pattern of a
//! date or a time there where it is not that of a single one, `key~` that of a time without a date,
//! and `key^` that of a date beside times that have a range pattern of their own. Where a range needs
//! fields that were not asked for, `key+` is the pattern of a date with them, and `key*` that of one
//! with its year added. `rf` is what stands between the ends.

use super::locales::Locale;

/// The letters of a skeleton, the date's first.
const LETTERS: &[u8; 12] = b"GyMEdBhHmsSz";
const DATE_LETTERS: usize = 5;

/// The fields asked for, each with its width: 1 for numeric or short, 2 for two digits, and for
/// names 3 short, 4 long, 5 narrow. A zone name goes by `zone_width`; keys do not tell how wide an era is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Skeleton([u8; 12]);

impl Skeleton {
    fn at(letter: u8) -> usize {
        LETTERS.iter().position(|&l| l == letter).expect("a skeleton letter")
    }

    pub(crate) fn get(&self, letter: u8) -> u8 {
        self.0[Self::at(letter)]
    }

    pub(crate) fn has(&self, letter: u8) -> bool {
        self.get(letter) != 0
    }

    pub(crate) fn with(mut self, letter: u8, width: u8) -> Self {
        self.0[Self::at(letter)] = width;
        self
    }

    /// With each of `letters` no wider than one.
    fn numeric(mut self, letters: &[u8]) -> Self {
        for &letter in letters {
            let width = &mut self.0[Self::at(letter)];
            *width = (*width).min(1);
        }
        self
    }

    pub(crate) fn date(mut self) -> Self {
        self.0[DATE_LETTERS..].fill(0);
        self
    }

    pub(crate) fn time(mut self) -> Self {
        self.0[..DATE_LETTERS].fill(0);
        self
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0 == [0; 12]
    }

    fn only(&self, letter: u8) -> bool {
        self.has(letter) && self.with(letter, 0).is_empty()
    }

    fn key(&self) -> String {
        let mut key = String::new();
        for (&letter, &width) in LETTERS.iter().zip(&self.0) {
            let width = if letter == b'G' { width.min(1) } else { width };
            (0..width).for_each(|_| key.push(char::from(letter)));
        }
        key
    }

    /// With a month or day of two digits asked for as a plain number.
    fn plain_digits(self) -> Self {
        let month = self.get(b'M');
        self.numeric(b"d").with(b'M', if month == 2 { 1 } else { month })
    }

    /// Whether there are seconds or a fraction beside an hour without minutes.
    fn lacks_minutes(&self) -> bool {
        (self.has(b'h') || self.has(b'H')) && !self.has(b'm') && (self.has(b's') || self.has(b'S'))
    }

    /// Without minutes, a single fraction digit takes the place of seconds of two digits.
    fn fraction_for_seconds(self) -> Self {
        if self.lacks_minutes() && self.get(b'S') == 1 && self.get(b's') == 2 { self.with(b's', 0) } else { self }
    }

    /// Whether a range of these times has a pattern of its own.
    fn has_range_rows(&self) -> bool {
        (self.has(b'h') || self.has(b'H')) && !self.has(b's') && !self.has(b'S') && !(self.has(b'B') && self.has(b'z'))
    }

    /// Whether any field is as fine as `difference`.
    fn shows(&self, difference: Difference) -> bool {
        let finer: &[u8] = match difference {
            Difference::Year => b"yMEdhHmsS",
            Difference::Month => b"MEdhHmsS",
            Difference::Day => b"EdhHmsS",
            Difference::HalfDay | Difference::Hour => b"hHmsS",
            Difference::Minute => b"msS",
            Difference::Second => b"sS",
            Difference::Fraction => b"S",
        };
        finer.iter().any(|&letter| self.has(letter))
    }

    /// The skeleton a pattern spells out.
    pub(crate) fn of(pattern: &str) -> Self {
        let mut skeleton = Skeleton::default();
        rewrite(pattern, "GyrMLEcdDCBhHmsSz", |c, n, _| {
            let (letter, width) = match c {
                'L' => (b'M', n),
                'r' => (b'y', 1),
                'D' | 'C' => (b'd', 1),
                'E' | 'c' => (b'E', if n <= 3 { 1 } else { n }),
                'G' | 'B' | 'z' => (c as u8, 1),
                _ => (c as u8, n),
            };
            skeleton = skeleton.with(letter, width);
        });
        skeleton
    }
}

/// The width that stands for a `timeZoneName` style in a skeleton. Patterns write `z` for all of them.
pub(crate) fn zone_width(style: &str) -> u8 {
    match style {
        "long" => 2,
        "shortOffset" => 3,
        "longOffset" => 4,
        "shortGeneric" => 5,
        "longGeneric" => 6,
        _ => 1,
    }
}

/// Calls `write` for each run of one of `letters` outside quotes, and copies everything else.
pub(crate) fn rewrite(pattern: &str, letters: &str, mut write: impl FnMut(char, u8, &mut String)) -> String {
    let mut out = String::with_capacity(pattern.len() + 8);
    let mut quoted = false;
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\'' {
            quoted = !quoted;
        }
        if quoted || !letters.contains(c) {
            out.push(c);
            continue;
        }
        let mut n = 1;
        while chars.next_if_eq(&c).is_some() {
            n += 1;
        }
        write(c, n, &mut out);
    }
    out
}

/// Gives the fields of a stored pattern the widths asked for.
fn widen(pattern: &str, wanted: Skeleton) -> String {
    rewrite(pattern, "yMLEcdhHKk", |c, n, out| {
        let width = match c {
            'y' if wanted.get(b'y') == 2 => 2,
            'd' if wanted.get(b'd') == 2 => 2,
            'M' | 'L' if n >= 3 => if wanted.get(b'M') >= 3 { wanted.get(b'M') } else { n },
            'M' | 'L' if wanted.get(b'M') == 2 => 2,
            'E' | 'c' if wanted.has(b'E') => wanted.get(b'E').max(3),
            'h' | 'H' | 'K' | 'k' if wanted.get(b'h') == 2 || wanted.get(b'H') == 2 => 2,
            _ => n,
        };
        (0..width).for_each(|_| out.push(c));
    })
}

/// The date keys to try in turn: as asked, then with numeric fields, the weekday and the month name
/// at their usual widths.
fn date_keys(key: Skeleton) -> [Skeleton; 5] {
    let mut numeric = key.numeric(b"yd");
    if key.get(b'M') == 2 {
        numeric = numeric.with(b'M', 1);
    }
    let named = if numeric.get(b'M') > 3 { numeric.with(b'M', 3) } else { numeric };
    [key, numeric, numeric.numeric(b"E"), named, named.numeric(b"E")]
}

/// The largest field in which the ends of a range differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Difference {
    Year,
    Month,
    Day,
    HalfDay,
    Hour,
    Minute,
    Second,
    Fraction,
}

impl Difference {
    fn letter(self) -> char {
        match self {
            Difference::Year => 'y',
            Difference::Month => 'M',
            Difference::Day => 'd',
            Difference::HalfDay => 'a',
            Difference::Hour => 'h',
            Difference::Minute => 'm',
            Difference::Second => 's',
            Difference::Fraction => 'S',
        }
    }

    fn in_date(self) -> bool {
        matches!(self, Difference::Year | Difference::Month | Difference::Day)
    }
}

/// The text before the first field of a pattern, its fields, and the text after the last.
fn edges(pattern: &str) -> (&str, &str, &str) {
    let mut quoted = false;
    let (mut first, mut last) = (pattern.len(), 0);
    for (at, b) in pattern.bytes().enumerate() {
        if b == b'\'' {
            quoted = !quoted;
        } else if !quoted && b.is_ascii_alphabetic() {
            first = first.min(at);
            last = at + 1;
        }
    }
    if last == 0 { (pattern, "", "") } else { (&pattern[..first], &pattern[first..last], &pattern[last..]) }
}

fn join(glue: &str, date: &str, time: &str) -> String {
    let (at_date, at_time) = (glue.find("{1}"), glue.find("{0}"));
    let (Some(at_date), Some(at_time)) = (at_date, at_time) else { return format!("{date}, {time}") };
    let mut out = String::with_capacity(glue.len() + date.len() + time.len());
    let (first, second, one, two) =
        if at_date < at_time { (at_date, at_time, date, time) } else { (at_time, at_date, time, date) };
    out.push_str(&glue[..first]);
    out.push_str(one);
    out.push_str(&glue[first + 3..second]);
    out.push_str(two);
    out.push_str(&glue[second + 3..]);
    out
}

/// A `dateStyle` or `timeStyle` by its first letter: `f`, `l`, `m` or `s`.
pub(crate) type Style = char;

/// The patterns of one locale in one calendar.
#[derive(Clone, Copy)]
pub(crate) struct Patterns {
    pub tables: &'static Locale,
    /// The calendar, where it is not the Gregorian one.
    pub calendar: Option<&'static str>,
    /// Whether the era was asked for. Other calendars show it with a year anyway.
    pub era: bool,
}

impl Patterns {
    /// A row the calendar does not change.
    fn row(self, key: &str) -> Option<&'static str> {
        self.tables.date(key)
    }

    /// A row of the calendar's own. The names of an unknown one come from English.
    pub(crate) fn calendar_row(self, key: &str) -> Option<&'static str> {
        let calendar = self.calendar?;
        self.row(&format!("{calendar}:{key}")).or_else(|| {
            let family = match calendar {
                "dangi" => "chinese",
                "ethioaa" => "ethiopic",
                _ => return None,
            };
            self.row(&format!("{family}:{key}"))
        })
    }

    /// A row for a time, or for what joins it to a date, which some calendars have their own way with.
    fn clock_row(self, key: &str) -> Option<&'static str> {
        self.calendar_row(key).or_else(|| self.calendar.and_then(|_| self.row(&format!("other:{key}")))).or_else(|| self.row(key))
    }

    fn counts_cycles(self) -> bool {
        matches!(self.calendar, Some("chinese" | "dangi"))
    }

    /// The pattern of a date with the fields of `key`.
    pub(crate) fn date(self, key: Skeleton) -> String {
        if key.only(b'G') {
            return "G".into();
        }
        let (era, month, day) = (key.get(b'G'), key.get(b'M'), key.get(b'd'));
        if era > 1 && !key.has(b'y') {
            // A long or narrow era goes beside a month or a day in another way than a short one.
            let rest = key.with(b'G', 0);
            let weekday = key.get(b'E');
            if weekday > 0 && month > 0 && day == 0 {
                // Either the weekday or the era is left out.
                if weekday == 5 || (weekday, era) == (4, 4) && month != 5 {
                    return self.date(key.with(b'E', 0));
                }
                if month != 5 && (era == 5 || weekday == 1 && matches!(month, 1 | 3)) {
                    return self.date(rest);
                }
            }
            let alone = !key.has(b'E') && (month == 0) != (day == 0) && month != 5;
            if let Some(row) = self.row("Ge").filter(|_| alone && (era == 5 || matches!(month.max(day), 1 | 3))) {
                return row.replace("{0}", &self.date(rest));
            }
        }
        let key = if era > 1 { key.with(b'G', 1) } else { key };
        let Some(calendar) = self.calendar else { return self.gregorian_date(key) };
        let has_eras = !self.counts_cycles() && calendar != "iso8601";
        let key = if has_eras && key.has(b'y') { key.with(b'G', 1) } else { key };
        let own = |mark: &str| {
            date_keys(key).into_iter().find_map(|k| Some((k, self.calendar_row(&format!("{mark}{}", k.key()))?)))
        };
        if let Some((k, row)) = if self.era { own("+") } else { None }.or_else(|| own("")) {
            return if k == key { row.into() } else { widen(row, key) };
        }
        let pattern = self.gregorian_date(key);
        if self.counts_cycles() {
            return rewrite(&pattern, "y", |_, _, out| out.push_str("r(U)"));
        }
        if has_eras && !self.era && matches!(key.get(b'M'), 1 | 2) {
            return rewrite(&pattern, "G", |_, _, out| out.push_str("GGGGG"));
        }
        pattern
    }

    fn gregorian_date(self, key: Skeleton) -> String {
        let found = date_keys(key).into_iter().find_map(|k| Some((k, self.row(&k.key())?)));
        match found {
            Some((k, row)) if k == key => row.into(),
            Some((_, row)) => widen(row, key),
            None => String::new(),
        }
    }

    /// The pattern of a time with the fields of `key`.
    pub(crate) fn time(self, key: Skeleton) -> String {
        let key = key.fraction_for_seconds();
        let digits = key.get(b'S');
        let rows = digits == 0 || key.lacks_minutes() && !key.has(b's');
        let pattern = self.time_row(if rows { key } else { key.with(b'S', 3) }).unwrap_or_default();
        rewrite(&pattern, "S", |c, _, out| (0..digits).for_each(|_| out.push(c)))
    }

    fn time_row(self, key: Skeleton) -> Option<String> {
        if let Some(row) = self.clock_row(&key.key()) {
            return Some(row.into());
        }
        if key.only(b'z') {
            return Some("z".into());
        }
        if key.lacks_minutes() {
            let hour = self.time_row(key.with(b's', 0).with(b'S', 0))?;
            return Some(self.hour_and_second(&hour, key, key.get(b'H') == 2));
        }
        if let Some(row) = self.clock_row(&key.numeric(b"hHms").key()) {
            return Some(widen(row, key));
        }
        if key.has(b'S') && (key.has(b'm') || key.has(b's')) {
            return Some(self.with_fraction(&self.time_row(key.with(b'S', 0).with(b's', key.get(b's').max(1)))?));
        }
        match key.get(b'z') {
            0 => None,
            1 => Some(self.time_row(key.with(b'z', 0))? + " z"),
            _ => self.time_row(key.with(b'z', 1)),
        }
    }

    /// Fraction digits follow the seconds.
    fn with_fraction(self, pattern: &str) -> String {
        let decimal = self.row("dec").unwrap_or(".");
        rewrite(pattern, "s", |c, n, out| {
            (0..n).for_each(|_| out.push(c));
            out.push_str(decimal);
            out.push_str("SSS");
        })
    }

    /// No locale has a pattern for an hour beside seconds or their fraction without the minutes: one
    /// follows the other in brackets, with its name. A `wide` hour of two digits comes after one digit.
    fn hour_and_second(self, hour: &str, key: Skeleton, wide: bool) -> String {
        let (seconds, fraction) = (key.get(b's'), key.get(b'S'));
        let one_digit = if seconds > 0 { seconds == 1 } else { fraction == 1 };
        if wide && one_digit && !key.has(b'z') {
            let row = self.row("Ah").unwrap_or("s ({0})");
            let row = match (seconds, fraction) {
                (_, 0) => row.into(),
                (0, _) => rewrite(row, "s", |_, _, out| out.push('S')),
                _ => self.with_fraction(row),
            };
            return row.replace("{0}", hour);
        }
        if seconds == 0 {
            return format!("{hour} ├'F14': SSS┤");
        }
        self.row("As").unwrap_or("{0} (s)").replace("{0}", hour)
    }

    /// The pattern of a weekday beside a time.
    fn weekday_and_time(self, key: Skeleton) -> String {
        if let Some(row) = self.row(&key.key()) {
            return row.into();
        }
        let numeric = key.numeric(b"hHms");
        if let Some(row) = self.row(&numeric.key()).or_else(|| self.row(&numeric.with(b'E', 1).key())) {
            return widen(row, key);
        }
        if key.get(b'z') > 1 {
            return self.weekday_and_time(key.with(b'z', 1));
        }
        join(self.glue(key.date()), &self.date(key.date()), &self.time(key.time()))
    }

    /// What joins a date of these fields to a time.
    fn glue(self, date: Skeleton) -> &'static str {
        let width = match date.get(b'M') {
            4 if date.has(b'E') => "jf",
            4 => "jl",
            3 => "jm",
            _ => "js",
        };
        self.clock_row(width).or_else(|| self.clock_row("js")).unwrap_or("{1}, {0}")
    }

    /// The pattern of one date, time, or date and time.
    pub(crate) fn single(self, key: Skeleton) -> String {
        let (date, time) = (key.date(), key.time());
        if time.is_empty() {
            return self.date(date);
        }
        if date.is_empty() {
            return self.time(time);
        }
        if date.only(b'E') {
            return self.weekday_and_time(key);
        }
        join(self.glue(date), &self.date(date), &self.time(time))
    }

    /// The pattern of a `timeStyle` in a 12-hour or 24-hour clock.
    fn time_style(self, style: Style, h24: bool) -> String {
        if let Some(row) = self.row(&format!("T{style}{}", if h24 { 'H' } else { 'h' })) {
            return row.into();
        }
        self.time(time_style_fields(style, h24))
    }

    fn date_style(self, style: Style) -> String {
        let key = format!("D{style}");
        let gregorian = self.row(&key).unwrap_or("y-MM-dd");
        match self.calendar {
            None => gregorian.into(),
            Some(_) => self.calendar_row(&key).map_or_else(|| self.date(Skeleton::of(gregorian)), String::from),
        }
    }

    fn style_glue(self, style: Style) -> &'static str {
        let row = self.clock_row(&format!("g{style}")).or_else(|| self.clock_row(&format!("j{style}")));
        row.or_else(|| self.clock_row("js")).unwrap_or("{1}, {0}")
    }

    /// The pattern of a `dateStyle`, a `timeStyle`, or both. `cycle` is the hour cycle in use.
    pub(crate) fn style(self, date: Option<Style>, time: Option<Style>, cycle: &str) -> String {
        let h24 = matches!(cycle, "h23" | "h24");
        let Some(time) = time else { return self.date_style(date.unwrap_or('m')) };
        let clock = self.time_style(time, h24);
        let Some(date) = date else { return clock };
        let day = self.date_style(date);
        if self.row("hc").is_some_and(|own| own != cycle) {
            // In another clock than the locale's the date is put together from its fields as well.
            let fields = Skeleton::of(&day);
            return join(self.glue(fields), &self.date(fields), &clock);
        }
        join(self.style_glue(date), &day, &clock)
    }

    /// A range row of dates under `key`. Names and a two-digit year keep the widths asked for, a
    /// two-digit month or day does not.
    fn date_range_row(self, key: Skeleton, difference: Difference) -> Option<String> {
        let row = |k: Skeleton| self.row(&format!("{}/{}", k.key(), difference.letter()));
        if let Some(row) = row(key) {
            return Some(row.into());
        }
        let mut wanted = key.with(b'd', 0);
        if key.get(b'M') < 3 {
            wanted = wanted.with(b'M', 0);
        }
        date_keys(key)[1..].iter().find_map(|k| row(*k)).map(|row| widen(row, wanted))
    }

    fn time_range_row(self, key: Skeleton, difference: Difference) -> Option<String> {
        let key = key.numeric(b"hHmsz");
        let row = |k: Skeleton| self.clock_row(&format!("{}/{}", k.key(), difference.letter()));
        if let Some(row) = row(key) {
            return Some(row.into());
        }
        row(key.with(b'z', 0)).filter(|_| key.has(b'z') && !key.has(b'B')).map(|row| format!("{row} z"))
    }

    /// A time in a range, with the hour as wide as the locale has it. `within_day` is for ends on the
    /// same day, `beside_date` for times shown with a date.
    fn range_time(self, key: Skeleton, within_day: bool, beside_date: bool) -> String {
        let key = key.fraction_for_seconds();
        let digits = key.get(b'S');
        if key.lacks_minutes() {
            let key = if key.has(b's') { key.with(b's', 1).with(b'S', 0) } else { key };
            let hour = self.range_time(key.with(b's', 0).with(b'S', 0), false, beside_date);
            let wide = key.get(b'H') == 2 || hour.contains("HH");
            return self.digits(self.hour_and_second(&hour, key, wide && within_day != beside_date), digits);
        }
        if digits > 0 {
            let whole = self.range_time(key.with(b'S', 0).with(b's', key.get(b's').max(1)), within_day, beside_date);
            return self.digits(self.with_fraction(&whole), digits);
        }
        let numeric = key.numeric(b"hHms");
        for k in [key.numeric(b"hH"), numeric, numeric.numeric(b"z"), numeric.with(b'z', 0)] {
            let name = k.key();
            let row = self.row(&format!("{name}~")).filter(|_| within_day).or_else(|| self.row(&format!("{name}@")));
            if let Some(row) = row {
                return if key.has(b'z') && !k.has(b'z') { format!("{row} z") } else { row.into() };
            }
        }
        self.time(numeric)
    }

    /// The width the locale gives an hour, `h` or `H`, beside minutes and seconds.
    pub(crate) fn usual_hour_width(self, hour: u8) -> u8 {
        let pattern = self.range_time(Skeleton::default().with(hour, 1).with(b'm', 1).with(b's', 1), false, false);
        Skeleton::of(&pattern).get(hour).max(1)
    }

    /// With as many fraction digits as were asked for.
    fn digits(self, pattern: String, digits: u8) -> String {
        rewrite(&pattern, "S", |c, _, out| (0..digits).for_each(|_| out.push(c)))
    }

    /// The date of a range, or beside times.
    fn range_date(self, key: Skeleton) -> String {
        let row = |k: Skeleton| self.row(&format!("{}@", k.key()));
        if let Some(row) = row(key) {
            return row.into();
        }
        let near = row(key.numeric(b"yd")).or_else(|| row(key.numeric(b"y").plain_digits()));
        near.map_or_else(|| self.date(key), |row| widen(row, key))
    }

    /// The date of a range with fields added to those asked for, which some locales write in another way.
    fn grown_date(self, key: Skeleton) -> String {
        self.grown_row(key, '+', key).unwrap_or_else(|| self.range_date(key))
    }

    /// A row filed under `key` and `mark`, with the widths of `wanted`.
    fn grown_row(self, key: Skeleton, mark: char, wanted: Skeleton) -> Option<String> {
        let (k, row) = date_keys(key).into_iter().find_map(|k| Some((k, self.row(&format!("{}{mark}", k.key()))?)))?;
        Some(if k == key { row.into() } else { widen(row, wanted) })
    }

    /// The date beside a range of times.
    fn beside(self, date: Skeleton, time: Skeleton) -> String {
        if !time.has_range_rows() {
            return self.range_date(if date.has(b'y') || date.has(b'd') { date.plain_digits() } else { date });
        }
        self.row(&format!("{}^", date.key())).map_or_else(|| self.range_date(date), String::from)
    }

    /// Both ends in full.
    fn both(self, pattern: &str) -> String {
        joined(pattern, self.clock_row("rf"))
    }

    /// The pattern of a range whose ends first differ in `difference`, unless no field shows it.
    pub(crate) fn range(self, key: Skeleton, difference: Difference) -> Option<String> {
        let (date, time) = (key.date(), key.time());
        let date = if date.is_empty() { date } else { Skeleton::of(&self.date(date)) };
        if !date.shows(difference) && !time.shows(difference) {
            return None;
        }
        let whole_days = difference.in_date();
        // A zone given as an offset is left out where dates have a range of their own.
        let offset = matches!(time.get(b'z'), 3 | 4);
        let bare = time.is_empty() || time.only(b'z') && offset
            && (date.has(b'd') && date.has(b'M') || self.date_range_row(range_key(date, difference), difference).is_some());
        if whole_days && bare {
            return Some(self.date_range(date, difference));
        }
        let narrow = !whole_days && (!date.is_empty() || self.time_range_row(time, difference).is_some());
        // Where a zone is named by its short name, one given as an offset is left out.
        let drops_offset = offset && (narrow || whole_days && date.is_empty());
        let time = if drops_offset { time.with(b'z', 0) } else { time };
        if whole_days {
            return Some(self.date_time_range(date, time, difference));
        }
        let times = self.time_range_row(time, difference).unwrap_or_else(|| {
            let time = if date.is_empty() { time } else { time.numeric(b"z") };
            self.both(&self.range_time(time, true, !date.is_empty()))
        });
        let times = if narrow { rewrite(&times, "z", |_, _, out| out.push('v')) } else { times };
        if date.is_empty() {
            return Some(times);
        }
        let glue = self.row("jr").or_else(|| self.row("js")).unwrap_or("{1}, {0}");
        Some(join(glue, &self.beside(date, time), &times))
    }

    fn date_range(self, date: Skeleton, difference: Difference) -> String {
        let wide = range_key(date, difference);
        let added = |letter| wide.has(letter) && !date.has(letter);
        if added(b'y') {
            if let Some(row) = self.grown_row(wide.with(b'y', 0), '*', wide) {
                return self.both(&row);
            }
        }
        self.date_range_row(wide, difference).unwrap_or_else(|| {
            let grown = added(b'y') || added(b'M');
            let day = if grown { self.grown_date(wide) } else { self.range_date(wide) };
            // A range of whole dates is worded alike in every calendar.
            joined(&day, if wide.has(b'd') && wide.has(b'M') { self.row("rf") } else { self.clock_row("rf") })
        })
    }

    /// Dates with times: both ends in full, with the date fields that tell them apart.
    fn date_time_range(self, date: Skeleton, time: Skeleton, difference: Difference) -> String {
        let mut wide = date;
        if date.is_empty() {
            wide = wide.with(b'y', 1).with(b'M', 1).with(b'd', 1);
        } else if time.has_range_rows() {
            let complete = match difference {
                Difference::Year => date.has(b'y'),
                Difference::Month => date.has(b'y') && date.has(b'M'),
                _ => date.has(b'd'),
            };
            if !complete {
                wide = wide.with(b'd', date.get(b'd').max(1));
                if difference != Difference::Day {
                    wide = wide.with(b'M', date.get(b'M').max(1));
                }
                if difference == Difference::Year {
                    wide = wide.with(b'y', 1);
                }
            }
        }
        let clock = self.range_time(time, false, !date.is_empty());
        if wide.only(b'E') && clock == self.time(time.numeric(b"hHms")) {
            return self.both(&self.weekday_and_time(merge(wide, time.numeric(b"hH"))));
        }
        let day = if date.is_empty() || wide == date { self.range_date(wide) } else { self.grown_date(wide) };
        self.both(&join(self.glue(wide), &day, &clock))
    }

    /// The same for styles, whose ranges are put together from their fields.
    pub(crate) fn style_range(self, date: Option<Style>, time: Option<Style>, cycle: &str, difference: Difference) -> Option<String> {
        if let (Some(style), None, None) = (date, time, self.calendar) {
            if let Some(row) = self.row(&format!("D{style}/{}", difference.letter())) {
                return Some(row.into());
            }
        }
        let day = date.map(|style| Skeleton::of(&self.date_style(style))).unwrap_or_default();
        let clock = time.map(|style| Skeleton::of(&self.time_style(style, matches!(cycle, "h23" | "h24")))).unwrap_or_default();
        // A full time has the long name of its zone.
        let clock = if time == Some('f') { clock.with(b'z', 2) } else { clock };
        self.range(merge(day, clock), difference)
    }
}

/// The pattern of a range with both ends in full and `dash` between them.
fn joined(pattern: &str, dash: Option<&str>) -> String {
    let (before, fields, after) = edges(pattern);
    let dash = dash.unwrap_or(" – ");
    format!("{before}{{{fields}}}{after}{dash}{before}{{{fields}}}{after}")
}

/// The fields a range of dates shows: with those that tell its ends apart, and one-digit numbers.
fn range_key(date: Skeleton, difference: Difference) -> Skeleton {
    let shown = |letter| date.has(letter);
    let mut wide = date;
    if shown(b'd') {
        let bare = date.only(b'd');
        if difference == Difference::Month && bare {
            wide = wide.with(b'M', 1);
        }
        if difference == Difference::Year && !shown(b'y') && (shown(b'M') || bare) {
            wide = wide.with(b'y', 1).with(b'M', date.get(b'M').max(1));
        }
    }
    if wide.get(b'M') == 2 && (shown(b'd') || wide.has(b'y') && !shown(b'E')) {
        wide = wide.with(b'M', 1);
    }
    if shown(b'd') && (wide.has(b'M') || !(shown(b'E') || shown(b'y') || shown(b'G'))) {
        wide = wide.with(b'd', 1);
    }
    wide
}

fn merge(date: Skeleton, time: Skeleton) -> Skeleton {
    let mut both = date;
    both.0[DATE_LETTERS..].copy_from_slice(&time.0[DATE_LETTERS..]);
    both
}

/// The fields of a `timeStyle`.
fn time_style_fields(style: Style, h24: bool) -> Skeleton {
    let fields = Skeleton::default().with(if h24 { b'H' } else { b'h' }, 1).with(b'm', 1);
    match style {
        's' => fields,
        'm' => fields.with(b's', 1),
        _ => fields.with(b's', 1).with(b'z', 1),
    }
}
