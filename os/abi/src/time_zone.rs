//! Local time: the machine's time zone file, POSIX `TZ` rules and the IANA zones they stand for.
//!
//! MakepadOS has no zone database. Its time zone is one line in [`TIME_ZONE_PATH`], an IANA name
//! (`Europe/Amsterdam`) or a POSIX rule (`CET-1CEST,M3.5.0,M10.5.0/3`). A name gives the rule its
//! zone follows today, so times from before a zone last changed its rule use today's rule too.

use crate::wall_clock::{days_from_civil, leap, month_len, unix_secs_to_civil};

/// The machine's time zone, kept through cache clears and system updates. No file: UTC.
pub const TIME_ZONE_PATH: &str = "/cache/etc/tz";

/// The rule the IANA zone `name` follows today, in any letter case.
pub fn posix_rule(name: &str) -> Option<&'static str> {
    ZONES.iter().find(|(_, names)| names.split(' ').any(|n| n.eq_ignore_ascii_case(name))).map(|(rule, _)| *rule)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PosixTz {
    pub std_abbr: [u8; 8],
    pub std_abbr_len: u8,
    pub dst_abbr: [u8; 8],
    pub dst_abbr_len: u8,
    pub std_east_secs: i32,
    pub dst_east_secs: i32,
    pub dst_rule: Option<DstRule>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DstRule {
    pub start: TzTransition,
    pub end: TzTransition,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TzTransition {
    MonthWeekDay { month: u8, week: u8, weekday: u8, at_secs: i32 },
    JulianNoLeap { day: u16, at_secs: i32 },
    JulianZero { day: u16, at_secs: i32 },
}

struct Parser<'a>(&'a [u8]);
impl Parser<'_> {
    fn eat(&mut self, byte: u8) -> bool {
        if let Some(tail) = self.0.strip_prefix(&[byte]) {
            self.0 = tail;
            true
        } else {
            false
        }
    }
    fn number(&mut self, low: i32, high: i32) -> Option<i32> {
        let n = self.0.iter().take_while(|c| c.is_ascii_digit()).count();
        if n == 0 {
            return None;
        }
        let mut v = 0i32;
        for &c in &self.0[..n] {
            v = v.checked_mul(10)?.checked_add(i32::from(c - b'0'))?;
        }
        self.0 = &self.0[n..];
        (low..=high).contains(&v).then_some(v)
    }
    fn name(&mut self) -> Option<([u8; 8], u8)> {
        let quoted = self.eat(b'<');
        let n = self.0.iter().take_while(|&&c| c.is_ascii_alphabetic() || quoted && (c.is_ascii_digit() || c == b'+' || c == b'-')).count();
        if !(3..=8).contains(&n) {
            return None;
        }
        let mut buf = [0; 8];
        buf[..n].copy_from_slice(&self.0[..n]);
        self.0 = &self.0[n..];
        if quoted && !self.eat(b'>') {
            return None;
        }
        Some((buf, n as u8))
    }
    fn hms(&mut self, max_hour: i32) -> Option<i32> {
        let sign = if self.eat(b'-') {
            -1
        } else {
            self.eat(b'+');
            1
        };
        let mut secs = self.number(0, max_hour)? * 3600;
        if self.eat(b':') {
            secs += self.number(0, 59)? * 60;
            if self.eat(b':') {
                secs += self.number(0, 59)?;
            }
        }
        Some(sign * secs)
    }
    fn time(&mut self) -> Option<i32> {
        if self.eat(b'/') {
            self.hms(167)
        } else {
            Some(7200)
        }
    }
    fn transition(&mut self) -> Option<TzTransition> {
        if self.eat(b'M') {
            let month = self.number(1, 12)? as u8;
            self.eat(b'.').then_some(())?;
            let week = self.number(1, 5)? as u8;
            self.eat(b'.').then_some(())?;
            let weekday = self.number(0, 6)? as u8;
            Some(TzTransition::MonthWeekDay { month, week, weekday, at_secs: self.time()? })
        } else if self.eat(b'J') {
            Some(TzTransition::JulianNoLeap { day: self.number(1, 365)? as u16, at_secs: self.time()? })
        } else {
            Some(TzTransition::JulianZero { day: self.number(0, 365)? as u16, at_secs: self.time()? })
        }
    }
}

impl TzTransition {
    fn instant(self, year: i32, east_before: i32) -> i64 {
        let (days, at) = match self {
            Self::MonthWeekDay { month, week, weekday, at_secs } => {
                let first = days_from_civil(year, month, 1);
                let mut n = (i64::from(weekday) - (first + 4)).rem_euclid(7) + i64::from(week - 1) * 7;
                if n >= i64::from(month_len(year, month)) {
                    n -= 7;
                }
                (first + n, at_secs)
            }
            Self::JulianNoLeap { day, at_secs } => {
                (days_from_civil(year, 1, 1) + i64::from(day - 1) + i64::from(day >= 60 && leap(year)), at_secs)
            }
            Self::JulianZero { day, at_secs } => (days_from_civil(year, 1, 1) + i64::from(day), at_secs),
        };
        days * 86400 + i64::from(at) - i64::from(east_before)
    }
}

impl PosixTz {
    pub const UTC: Self = Self {
        std_abbr: *b"UTC\0\0\0\0\0",
        std_abbr_len: 3,
        dst_abbr: [0; 8],
        dst_abbr_len: 0,
        std_east_secs: 0,
        dst_east_secs: 0,
        dst_rule: None,
    };

    /// A time zone as `TZ` and [`TIME_ZONE_PATH`] write it: an IANA name or a POSIX rule, after an
    /// optional `:` and with any blanks around it.
    pub fn from_spec(spec: &[u8]) -> Option<Self> {
        let spec = spec.trim_ascii();
        let spec = spec.strip_prefix(b":").unwrap_or(spec);
        let rule = core::str::from_utf8(spec).ok().and_then(posix_rule);
        Self::parse(rule.map_or(spec, str::as_bytes))
    }

    pub fn parse(spec: &[u8]) -> Option<Self> {
        let mut p = Parser(spec);
        let mut tz = Self::UTC;
        (tz.std_abbr, tz.std_abbr_len) = p.name()?;
        tz.std_east_secs = -p.hms(24)?;
        tz.dst_east_secs = tz.std_east_secs;
        if p.0.is_empty() {
            return Some(tz);
        }
        (tz.dst_abbr, tz.dst_abbr_len) = p.name()?;
        tz.dst_east_secs = if p.0.is_empty() || p.0.starts_with(b",") { tz.std_east_secs + 3600 } else { -p.hms(24)? };
        // Conventional default rules for a DST abbreviation without transition dates.
        if p.0.is_empty() {
            p = Parser(b",M3.2.0,M11.1.0");
        }
        p.eat(b',').then_some(())?;
        let start = p.transition()?;
        p.eat(b',').then_some(())?;
        tz.dst_rule = Some(DstRule { start, end: p.transition()? });
        p.0.is_empty().then_some(tz)
    }

    pub fn offset_at(&self, unix_secs: i64) -> (i32, bool) {
        let Some(rule) = self.dst_rule else { return (self.std_east_secs, false) };
        let year = unix_secs_to_civil(unix_secs).year;
        // A transition time can spill into an adjacent year. Select the most recent event.
        let mut latest = i64::MIN;
        let mut dst = false;
        for y in year.saturating_sub(1)..=year.saturating_add(1) {
            for (at, active) in [(rule.start.instant(y, self.std_east_secs), true), (rule.end.instant(y, self.dst_east_secs), false)] {
                if at <= unix_secs && at >= latest {
                    latest = at;
                    dst = active;
                }
            }
        }
        (if dst { self.dst_east_secs } else { self.std_east_secs }, dst)
    }
}

/// Every IANA zone and link under the POSIX rule that closes its record in the public-domain tz
/// database, release 2026f. Each has reached that rule by December 2026, but for Havana, which
/// stays on daylight time until 14 March 2027.
pub const ZONES: &[(&str, &str)] = &[
    ("<+00>0", "Africa/Casablanca Africa/El_Aaiun"),
    ("<+00>0<+02>-2,M3.5.0/1,M10.5.0/3", "Antarctica/Troll"),
    ("<+01>-1", "Etc/GMT-1"),
    ("<+02>-2", "Etc/GMT-2"),
    ("<+0330>-3:30", "Asia/Tehran Iran"),
    ("<+03>-3", "\
        Antarctica/Syowa Asia/Aden Asia/Amman Asia/Baghdad Asia/Bahrain Asia/Damascus Asia/Istanbul Asia/Kuwait Asia/Qatar \
        Asia/Riyadh Etc/GMT-3 Europe/Istanbul Europe/Minsk Turkey"),
    ("<+0430>-4:30", "Asia/Kabul"),
    ("<+04>-4", "\
        Asia/Baku Asia/Dubai Asia/Muscat Asia/Tbilisi Asia/Yerevan Etc/GMT-4 Europe/Astrakhan Europe/Samara Europe/Saratov \
        Europe/Ulyanovsk Indian/Mahe Indian/Mauritius Indian/Reunion"),
    ("<+0530>-5:30", "Asia/Colombo"),
    ("<+0545>-5:45", "Asia/Kathmandu Asia/Katmandu"),
    ("<+05>-5", "\
        Antarctica/Mawson Antarctica/Vostok Asia/Almaty Asia/Aqtau Asia/Aqtobe Asia/Ashgabat Asia/Ashkhabad Asia/Atyrau \
        Asia/Dushanbe Asia/Oral Asia/Qostanay Asia/Qyzylorda Asia/Samarkand Asia/Tashkent Asia/Yekaterinburg Etc/GMT-5 \
        Indian/Kerguelen Indian/Maldives"),
    ("<+0630>-6:30", "Asia/Rangoon Asia/Yangon Indian/Cocos"),
    ("<+06>-6", "\
        Asia/Bishkek Asia/Dacca Asia/Dhaka Asia/Kashgar Asia/Omsk Asia/Thimbu Asia/Thimphu Asia/Urumqi Etc/GMT-6 Indian/Chagos"),
    ("<+07>-7", "\
        Antarctica/Davis Asia/Bangkok Asia/Barnaul Asia/Ho_Chi_Minh Asia/Hovd Asia/Krasnoyarsk Asia/Novokuznetsk \
        Asia/Novosibirsk Asia/Phnom_Penh Asia/Saigon Asia/Tomsk Asia/Vientiane Etc/GMT-7 Indian/Christmas"),
    ("<+0845>-8:45", "Australia/Eucla"),
    ("<+08>-8", "\
        Antarctica/Casey Asia/Brunei Asia/Choibalsan Asia/Irkutsk Asia/Kuala_Lumpur Asia/Kuching Asia/Singapore \
        Asia/Ulaanbaatar Asia/Ulan_Bator Etc/GMT-8 Singapore"),
    ("<+09>-9", "Asia/Chita Asia/Dili Asia/Khandyga Asia/Yakutsk Etc/GMT-9 Pacific/Palau"),
    ("<+1030>-10:30<+11>-11,M10.1.0,M4.1.0", "Australia/LHI Australia/Lord_Howe"),
    ("<+10>-10", "\
        Antarctica/DumontDUrville Asia/Ust-Nera Asia/Vladivostok Etc/GMT-10 Pacific/Chuuk Pacific/Port_Moresby Pacific/Truk \
        Pacific/Yap"),
    ("<+11>-11", "\
        Asia/Magadan Asia/Sakhalin Asia/Srednekolymsk Etc/GMT-11 Pacific/Bougainville Pacific/Efate Pacific/Guadalcanal \
        Pacific/Kosrae Pacific/Noumea Pacific/Pohnpei Pacific/Ponape"),
    ("<+11>-11<+12>,M10.1.0,M4.1.0/3", "Pacific/Norfolk"),
    ("<+1245>-12:45<+1345>,M9.5.0/2:45,M4.1.0/3:45", "NZ-CHAT Pacific/Chatham"),
    ("<+12>-12", "\
        Asia/Anadyr Asia/Kamchatka Etc/GMT-12 Kwajalein Pacific/Fiji Pacific/Funafuti Pacific/Kwajalein Pacific/Majuro \
        Pacific/Nauru Pacific/Tarawa Pacific/Wake Pacific/Wallis"),
    ("<+13>-13", "Etc/GMT-13 Pacific/Apia Pacific/Enderbury Pacific/Fakaofo Pacific/Kanton Pacific/Tongatapu"),
    ("<+14>-14", "Etc/GMT-14 Pacific/Kiritimati"),
    ("<-01>1", "Atlantic/Cape_Verde Etc/GMT+1"),
    ("<-01>1<+00>,M3.5.0/0,M10.5.0/1", "Atlantic/Azores"),
    ("<-02>2", "America/Noronha Atlantic/South_Georgia Brazil/DeNoronha Etc/GMT+2"),
    ("<-02>2<-01>,M3.5.0/-1,M10.5.0/0", "America/Godthab America/Nuuk America/Scoresbysund"),
    ("<-03>3", "\
        America/Araguaina America/Argentina/Buenos_Aires America/Argentina/Catamarca America/Argentina/ComodRivadavia \
        America/Argentina/Cordoba America/Argentina/Jujuy America/Argentina/La_Rioja America/Argentina/Mendoza \
        America/Argentina/Rio_Gallegos America/Argentina/Salta America/Argentina/San_Juan America/Argentina/San_Luis \
        America/Argentina/Tucuman America/Argentina/Ushuaia America/Asuncion America/Bahia America/Belem America/Buenos_Aires \
        America/Catamarca America/Cayenne America/Cordoba America/Coyhaique America/Fortaleza America/Jujuy America/Maceio \
        America/Mendoza America/Montevideo America/Paramaribo America/Punta_Arenas America/Recife America/Rosario \
        America/Santarem America/Sao_Paulo Antarctica/Palmer Antarctica/Rothera Atlantic/Stanley Brazil/East Etc/GMT+3"),
    ("<-03>3<-02>,M3.2.0,M11.1.0", "America/Miquelon"),
    ("<-04>4", "\
        America/Boa_Vista America/Campo_Grande America/Caracas America/Cuiaba America/Guyana America/La_Paz America/Manaus \
        America/Porto_Velho Brazil/West Etc/GMT+4"),
    ("<-04>4<-03>,M9.1.6/24,M4.1.6/24", "America/Santiago Chile/Continental"),
    ("<-05>5", "\
        America/Bogota America/Eirunepe America/Guayaquil America/Lima America/Porto_Acre America/Rio_Branco Brazil/Acre \
        Etc/GMT+5"),
    ("<-06>6", "Etc/GMT+6 Pacific/Galapagos"),
    ("<-06>6<-05>,M9.1.6/22,M4.1.6/22", "Chile/EasterIsland Pacific/Easter"),
    ("<-07>7", "Etc/GMT+7"),
    ("<-08>8", "Etc/GMT+8 Pacific/Pitcairn"),
    ("<-0930>9:30", "Pacific/Marquesas"),
    ("<-09>9", "Etc/GMT+9 Pacific/Gambier"),
    ("<-10>10", "Etc/GMT+10 Pacific/Rarotonga Pacific/Tahiti"),
    ("<-11>11", "Etc/GMT+11 Pacific/Niue"),
    ("<-12>12", "Etc/GMT+12"),
    ("ACST-9:30", "Australia/Darwin Australia/North"),
    ("ACST-9:30ACDT,M10.1.0,M4.1.0/3", "Australia/Adelaide Australia/Broken_Hill Australia/South Australia/Yancowinna"),
    ("AEST-10", "Australia/Brisbane Australia/Lindeman Australia/Queensland"),
    ("AEST-10AEDT,M10.1.0,M4.1.0/3", "\
        Antarctica/Macquarie Australia/ACT Australia/Canberra Australia/Currie Australia/Hobart Australia/Melbourne \
        Australia/NSW Australia/Sydney Australia/Tasmania Australia/Victoria"),
    ("AKST9AKDT,M3.2.0,M11.1.0", "\
        America/Anchorage America/Juneau America/Metlakatla America/Nome America/Sitka America/Yakutat US/Alaska"),
    ("AST4", "\
        America/Anguilla America/Antigua America/Aruba America/Barbados America/Blanc-Sablon America/Curacao America/Dominica \
        America/Grenada America/Guadeloupe America/Kralendijk America/Lower_Princes America/Marigot America/Martinique \
        America/Montserrat America/Port_of_Spain America/Puerto_Rico America/Santo_Domingo America/St_Barthelemy \
        America/St_Kitts America/St_Lucia America/St_Thomas America/St_Vincent America/Tortola America/Virgin"),
    ("AST4ADT,M3.2.0,M11.1.0", "\
        America/Glace_Bay America/Goose_Bay America/Halifax America/Moncton America/Thule Atlantic/Bermuda Canada/Atlantic"),
    ("AWST-8", "Australia/Perth Australia/West"),
    ("CAT-2", "\
        Africa/Blantyre Africa/Bujumbura Africa/Gaborone Africa/Harare Africa/Juba Africa/Khartoum Africa/Kigali \
        Africa/Lubumbashi Africa/Lusaka Africa/Maputo Africa/Windhoek"),
    ("CET-1", "Africa/Algiers Africa/Tunis"),
    ("CET-1CEST,M3.5.0,M10.5.0/3", "\
        Africa/Ceuta Arctic/Longyearbyen Atlantic/Jan_Mayen CET Europe/Amsterdam Europe/Andorra Europe/Belgrade Europe/Berlin \
        Europe/Bratislava Europe/Brussels Europe/Budapest Europe/Busingen Europe/Copenhagen Europe/Gibraltar Europe/Ljubljana \
        Europe/Luxembourg Europe/Madrid Europe/Malta Europe/Monaco Europe/Oslo Europe/Paris Europe/Podgorica Europe/Prague \
        Europe/Rome Europe/San_Marino Europe/Sarajevo Europe/Skopje Europe/Stockholm Europe/Tirane Europe/Vaduz Europe/Vatican \
        Europe/Vienna Europe/Warsaw Europe/Zagreb Europe/Zurich MET Poland"),
    ("CST-8", "Asia/Chongqing Asia/Chungking Asia/Harbin Asia/Macao Asia/Macau Asia/Shanghai Asia/Taipei PRC ROC"),
    ("CST5CDT,M3.2.0/0,M11.1.0/1", "America/Havana Cuba"),
    ("CST6", "\
        America/Bahia_Banderas America/Belize America/Chihuahua America/Costa_Rica America/Edmonton America/El_Salvador \
        America/Guatemala America/Inuvik America/Managua America/Merida America/Mexico_City America/Monterrey America/Regina \
        America/Swift_Current America/Tegucigalpa America/Yellowknife Canada/Mountain Canada/Saskatchewan Mexico/General"),
    ("CST6CDT,M3.2.0,M11.1.0", "\
        America/Chicago America/Indiana/Knox America/Indiana/Tell_City America/Knox_IN America/Matamoros America/Menominee \
        America/North_Dakota/Beulah America/North_Dakota/Center America/North_Dakota/New_Salem America/Ojinaga \
        America/Rankin_Inlet America/Resolute CST6CDT US/Central US/Indiana-Starke"),
    ("ChST-10", "Pacific/Guam Pacific/Saipan"),
    ("EAT-3", "\
        Africa/Addis_Ababa Africa/Asmara Africa/Asmera Africa/Dar_es_Salaam Africa/Djibouti Africa/Kampala Africa/Mogadishu \
        Africa/Nairobi Indian/Antananarivo Indian/Comoro Indian/Mayotte"),
    ("EET-2", "Africa/Tripoli Europe/Kaliningrad Libya"),
    ("EET-2EEST,M3.4.4/50,M10.4.4/50", "Asia/Gaza Asia/Hebron"),
    ("EET-2EEST,M3.5.0/0,M10.5.0/0", "Asia/Beirut"),
    ("EET-2EEST,M3.5.0/3,M10.5.0/4", "\
        Asia/Famagusta Asia/Nicosia EET Europe/Athens Europe/Bucharest Europe/Chisinau Europe/Helsinki Europe/Kiev Europe/Kyiv \
        Europe/Mariehamn Europe/Nicosia Europe/Riga Europe/Sofia Europe/Tallinn Europe/Tiraspol Europe/Uzhgorod Europe/Vilnius \
        Europe/Zaporozhye"),
    ("EET-2EEST,M4.5.5/0,M10.5.4/24", "Africa/Cairo Egypt"),
    ("EST5", "\
        America/Atikokan America/Cancun America/Cayman America/Coral_Harbour America/Jamaica America/Panama \
        America/Rainy_River America/Winnipeg Canada/Central EST Jamaica"),
    ("EST5EDT,M3.2.0,M11.1.0", "\
        America/Detroit America/Fort_Wayne America/Grand_Turk America/Indiana/Indianapolis America/Indiana/Marengo \
        America/Indiana/Petersburg America/Indiana/Vevay America/Indiana/Vincennes America/Indiana/Winamac \
        America/Indianapolis America/Iqaluit America/Kentucky/Louisville America/Kentucky/Monticello America/Louisville \
        America/Montreal America/Nassau America/New_York America/Nipigon America/Pangnirtung America/Port-au-Prince \
        America/Thunder_Bay America/Toronto Canada/Eastern EST5EDT US/East-Indiana US/Eastern US/Michigan"),
    ("GMT0", "\
        Africa/Abidjan Africa/Accra Africa/Bamako Africa/Banjul Africa/Bissau Africa/Conakry Africa/Dakar Africa/Freetown \
        Africa/Lome Africa/Monrovia Africa/Nouakchott Africa/Ouagadougou Africa/Sao_Tome Africa/Timbuktu America/Danmarkshavn \
        Atlantic/Reykjavik Atlantic/St_Helena Etc/GMT Etc/GMT+0 Etc/GMT-0 Etc/GMT0 Etc/Greenwich GMT GMT+0 GMT-0 GMT0 \
        Greenwich Iceland"),
    ("GMT0BST,M3.5.0/1,M10.5.0", "\
        Europe/Belfast Europe/Guernsey Europe/Isle_of_Man Europe/Jersey Europe/London GB GB-Eire"),
    ("GMT0IST,M3.5.0/1,M10.5.0", "Eire Europe/Dublin"),
    ("HKT-8", "Asia/Hong_Kong Hongkong"),
    ("HST10", "HST Pacific/Honolulu Pacific/Johnston US/Hawaii"),
    ("HST10HDT,M3.2.0,M11.1.0", "America/Adak America/Atka US/Aleutian"),
    ("IST-2IDT,M3.4.4/26,M10.5.0", "Asia/Jerusalem Asia/Tel_Aviv Israel"),
    ("IST-5:30", "Asia/Calcutta Asia/Kolkata"),
    ("JST-9", "Asia/Tokyo Japan"),
    ("KST-9", "Asia/Pyongyang Asia/Seoul ROK"),
    ("MSK-3", "Europe/Kirov Europe/Moscow Europe/Simferopol Europe/Volgograd W-SU"),
    ("MST7", "\
        America/Creston America/Dawson America/Dawson_Creek America/Fort_Nelson America/Hermosillo America/Mazatlan \
        America/Phoenix America/Vancouver America/Whitehorse Canada/Pacific Canada/Yukon MST Mexico/BajaSur US/Arizona"),
    ("MST7MDT,M3.2.0,M11.1.0", "\
        America/Boise America/Cambridge_Bay America/Ciudad_Juarez America/Denver America/Shiprock MST7MDT Navajo US/Mountain"),
    ("NST3:30NDT,M3.2.0,M11.1.0", "America/St_Johns Canada/Newfoundland"),
    ("NZST-12NZDT,M9.5.0,M4.1.0/3", "Antarctica/McMurdo Antarctica/South_Pole NZ Pacific/Auckland"),
    ("PKT-5", "Asia/Karachi"),
    ("PST-8", "Asia/Manila"),
    ("PST8PDT,M3.2.0,M11.1.0", "\
        America/Ensenada America/Los_Angeles America/Santa_Isabel America/Tijuana Mexico/BajaNorte PST8PDT US/Pacific"),
    ("SAST-2", "Africa/Johannesburg Africa/Maseru Africa/Mbabane"),
    ("SST11", "Pacific/Midway Pacific/Pago_Pago Pacific/Samoa US/Samoa"),
    ("UTC0", "Etc/UCT Etc/UTC Etc/Universal Etc/Zulu UCT UTC Universal Zulu"),
    ("WAT-1", "\
        Africa/Bangui Africa/Brazzaville Africa/Douala Africa/Kinshasa Africa/Lagos Africa/Libreville Africa/Luanda \
        Africa/Malabo Africa/Ndjamena Africa/Niamey Africa/Porto-Novo"),
    ("WET0WEST,M3.5.0/1,M10.5.0", "\
        Atlantic/Canary Atlantic/Faeroe Atlantic/Faroe Atlantic/Madeira Europe/Lisbon Portugal WET"),
    ("WIB-7", "Asia/Jakarta Asia/Pontianak"),
    ("WIT-9", "Asia/Jayapura"),
    ("WITA-8", "Asia/Makassar Asia/Ujung_Pandang"),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wall_clock::{civil_to_unix_secs, CivilDateTime};
    fn secs(year: i32, month: u8, day: u8, hour: u8) -> i64 {
        civil_to_unix_secs(CivilDateTime { year, month, day, hour, ..Default::default() }).unwrap()
    }

    #[test]
    fn posix_tz_northern_and_southern_dst() {
        for (spec, start, end, std, dst) in [
            (&b"CET-1CEST,M3.5.0,M10.5.0/3"[..], secs(2026, 3, 29, 1), secs(2026, 10, 25, 1), 3600, 7200),
            (b"EST5EDT,M3.2.0,M11.1.0", secs(2026, 3, 8, 7), secs(2026, 11, 1, 6), -18000, -14400),
            (b"AEST-10AEDT,M10.1.0,M4.1.0/3", secs(2026, 10, 3, 16), secs(2026, 4, 4, 16), 36000, 39600),
            (b"AAA0BBB,J60/0,300/1", secs(2024, 3, 1, 0), secs(2024, 10, 27, 0), 0, 3600),
        ] {
            let tz = PosixTz::parse(spec).unwrap();
            for (at, offset, active) in [(start - 1, std, false), (start, dst, true), (end - 1, dst, true), (end, std, false)] {
                assert_eq!(tz.offset_at(at), (offset, active));
            }
        }
        assert_eq!(PosixTz::parse(b"UTC0"), Some(PosixTz::UTC));
        assert_eq!(PosixTz::parse(b"IST-5:30").unwrap().offset_at(0), (19800, false));
        assert!(PosixTz::parse(b"ABC9999999999999").is_none());
    }

    #[test]
    fn every_zone_has_a_rule_and_names_change_on_their_dates() {
        let mut seen = std::collections::BTreeSet::new();
        for (rule, names) in ZONES {
            assert!(PosixTz::parse(rule.as_bytes()).is_some(), "{rule}");
            for name in names.split(' ') { assert!(!name.is_empty() && seen.insert(name.to_ascii_lowercase()), "{name:?}"); }
        }
        for (name, at, before, after) in [
            ("Europe/Amsterdam", secs(2026, 3, 29, 1), 3600, 7200),
            ("Europe/Amsterdam", secs(2026, 10, 25, 1), 7200, 3600),
            ("America/New_York", secs(2026, 3, 8, 7), -18000, -14400),
            ("Australia/Sydney", secs(2026, 10, 3, 16), 36000, 39600),
            ("America/Nuuk", secs(2026, 3, 29, 1), -7200, -3600), // changes the evening before, local time
        ] {
            let tz = PosixTz::from_spec(name.as_bytes()).unwrap();
            assert_eq!((tz.offset_at(at - 1).0, tz.offset_at(at).0), (before, after), "{name}");
        }
        let amsterdam = PosixTz::parse(b"CET-1CEST,M3.5.0,M10.5.0/3");
        for spec in [&b"Europe/Amsterdam\n"[..], b":Europe/Amsterdam", b"europe/amsterdam", b" CET-1CEST,M3.5.0,M10.5.0/3\n"] {
            assert_eq!(PosixTz::from_spec(spec), amsterdam);
        }
        assert_eq!(PosixTz::from_spec(b"UTC"), Some(PosixTz::UTC));
        for bad in [&b""[..], b"Mars/Olympus", b"../etc/passwd", b"\xff"] { assert_eq!(PosixTz::from_spec(bad), None); }
    }
}
