//! Wave 7: Pure-Rust, zero-unsafe ECMA-402 `Intl` engine and `Temporal` Intl402
//! calendars & IANA time zones integration tests (with stress GC).

#![forbid(unsafe_code)]
use makepad_js::JsRuntime;

fn eval_str(src: &str) -> String {
    let mut rt = JsRuntime::new();
    rt.set_stress_gc(true);
    match rt.eval(src, "w7_intl.js") {
        Ok(v) => rt.to_rust_string(v).unwrap_or_else(|_| "<unprintable>".into()),
        Err(e) => format!("Uncaught {}", rt.describe_exception(&e)),
    }
}

fn check(cases: &[(&str, &str)]) {
    for (src, expected) in cases {
        assert_eq!(&eval_str(src), expected, "script: {src}");
    }
}

#[test]
fn w7_intl_locale_and_supported_values() {
    check(&[
        (
            "var l = new Intl.Locale('zh-Hans-CN-u-ca-chinese-hc-h23-nu-hanidec');
             [l.language, l.script, l.region, l.calendar, l.hourCycle, l.numberingSystem, l.baseName].join('|')",
            "zh|Hans|CN|chinese|h23|hanidec|zh-Hans-CN",
        ),
        (
            "[new Intl.Locale('en').maximize().toString(), new Intl.Locale('zh-TW').maximize().toString(),
              new Intl.Locale('en-Latn-US').minimize().toString(), new Intl.Locale('zh-Hant-TW').minimize().toString()].join('|')",
            "en-Latn-US|zh-Hant-TW|en|zh-TW",
        ),
        (
            "var ar = new Intl.Locale('ar-EG'); var us = new Intl.Locale('en-US');
             [ar.getTextInfo().direction, us.getTextInfo().direction, us.getWeekInfo().firstDay,
              us.getWeekInfo().weekend.join(','), us.getTimeZones().includes('America/New_York'),
              ar.getCalendars().length > 0, ar.getNumberingSystems().length > 0].join('|')",
            "rtl|ltr|7|6,7|true|true|true",
        ),
        (
            "['calendar', 'collation', 'currency', 'numberingSystem', 'timeZone', 'unit']
              .map(k => Intl.supportedValuesOf(k).length > 0).join(',')",
            "true,true,true,true,true,true",
        ),
        (
            "[Intl.supportedValuesOf('calendar').includes('hebrew'),
              Intl.supportedValuesOf('calendar').includes('chinese'),
              Intl.supportedValuesOf('timeZone').includes('America/New_York'),
              Intl.supportedValuesOf('timeZone').includes('UTC'),
              Intl.supportedValuesOf('unit').includes('kilometer')].join(',')",
            "true,true,true,true,true",
        ),
    ]);
}

#[test]
fn w7_intl_datetime_display_duration_segmenter() {
    check(&[
        (
            "var d = Date.UTC(2024, 2, 10, 15, 30, 45);
             var dtf = new Intl.DateTimeFormat('en-US', {
               timeZone: 'America/New_York', year: 'numeric', month: '2-digit', day: '2-digit',
               hour: '2-digit', minute: '2-digit', hourCycle: 'h23', timeZoneName: 'short'
             });
             [dtf.format(d), dtf.formatToParts(d).some(p => p.type === 'timeZoneName'),
              dtf.formatRange(d, d + 3600000).includes('11:30') && dtf.formatRange(d, d + 3600000).includes('12:30')].join('|')",
            "03/10/2024, 11:30 EDT|true|true",
        ),
        (
            "var dnLang = new Intl.DisplayNames('en', { type: 'language' });
             var dnReg = new Intl.DisplayNames('en', { type: 'region' });
             var dnCur = new Intl.DisplayNames('en', { type: 'currency' });
             var dnCal = new Intl.DisplayNames('en', { type: 'calendar' });
             [dnLang.of('fr'), dnReg.of('JP'), dnCur.of('EUR'), dnCal.of('gregory')].join('|')",
            "French|Japan|Euro|Gregorian Calendar",
        ),
        (
            "var df1 = new Intl.DurationFormat('en', { style: 'long' });
             var df2 = new Intl.DurationFormat('en', { style: 'digital' });
             [df1.format({ hours: 1, minutes: 30, seconds: 5 }),
              df2.format({ hours: 1, minutes: 5, seconds: 9 })].join('|')",
            "1 hour, 30 minutes, 5 seconds|1:05:09",
        ),
        (
            "var gs = new Intl.Segmenter('en', { granularity: 'grapheme' });
             var ws = new Intl.Segmenter('en', { granularity: 'word' });
             var ss = new Intl.Segmenter('en', { granularity: 'sentence' });
             var graphemeCount = [...gs.segment('e\\u0301\\u{1F1FA}\\u{1F1F8}')].length;
             var words = [...ws.segment('Hello, world!')].filter(s => s.isWordLike).map(s => s.segment).join('/');
             var sents = [...ss.segment('Hi there. How are you?')].length;
             [graphemeCount, words, sents, ws.segment('Hello world').containing(6).segment].join('|')",
            "2|Hello/world|2|world",
        ),
        (
            "var nf = new Intl.NumberFormat('en-US', { numberingSystem: 'arab', maximumFractionDigits: 2 });
             var pr = new Intl.PluralRules('en-US');
             [nf.format(123), nf.formatRange(1, 5), pr.selectRange(1, 2),
              'I'.toLocaleLowerCase('tr'), 'i'.toLocaleUpperCase('tr'),
              '\\u0307'.length].join('|')",
            "١٢٣|١–٥|other|ı|İ|1",
        ),
    ]);
}

#[test]
fn w7_temporal_intl402_calendars_and_timezones() {
    check(&[
        (
            "['iso8601','gregory','buddhist','roc','japanese','coptic','ethiopic','ethioaa',
              'indian','persian','islamic-civil','islamic-tbla','islamic-umalqura','hebrew','chinese','dangi']
              .every(cal => {
                var pd = Temporal.PlainDate.from({ year: 2024, month: 6, day: 15 }).withCalendar(cal);
                var rt = Temporal.PlainDate.from({ calendar: cal, year: pd.year, monthCode: pd.monthCode, day: pd.day });
                return rt.equals(pd);
              })",
            "true",
        ),
        (
            "var a = new Temporal.PlainDate(2016, 7, 31, 'chinese');
             var b = new Temporal.PlainDate(2017, 7, 31, 'chinese');
             var d = b.since(a, { largestUnit: 'years' });
             [d.years, d.months, d.days].join(',')",
            "0,12,11",
        ),
        (
            "var spring = Temporal.ZonedDateTime.from('2024-03-10T12:00[America/New_York]');
             var fall = Temporal.ZonedDateTime.from('2024-11-03T12:00[America/New_York]');
             var lh = Temporal.ZonedDateTime.from('2020-10-04T12:00[Australia/Lord_Howe]');
             var sg = Temporal.ZonedDateTime.from('1933-01-01T12:00[Asia/Singapore]');
             [spring.hoursInDay, fall.hoursInDay, lh.hoursInDay, Math.round(sg.hoursInDay * 60)].join('|')",
            "23|25|23.5|1420",
        ),
        (
            "var paris = new Temporal.PlainDateTime(1800, 1, 1).toZonedDateTime('Europe/Paris');
             var first = paris.getTimeZoneTransition('next');
             var kolkata = Temporal.ZonedDateTime.from('2024-06-15T12:00[Asia/Kolkata]');
             [paris.toString(), first.toString(), kolkata.getTimeZoneTransition('next') === null,
              kolkata.getTimeZoneTransition('previous') !== null].join('|')",
            "1800-01-01T00:00:00+00:09[Europe/Paris]|1911-03-10T23:50:39+00:00[Europe/Paris]|true|true",
        ),
        (
            "var z = Temporal.Instant.from('1976-11-18T14:23:30Z');
             var s1 = z.toLocaleString('en-US', { timeZone: 'America/New_York' });
             var s2 = z.toLocaleString('en-US', { timeZone: 'America/New_York', timeZoneName: 'short' });
             String(s2.length > s1.length && s2.includes('EST'))",
            "true",
        ),
    ]);
}
