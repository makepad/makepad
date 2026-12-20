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
fn intl_constructor_contracts_and_locale_keywords() {
    check(&[
        (
            "['NumberFormat', 'PluralRules', 'RelativeTimeFormat', 'ListFormat', 'Collator',
              'DateTimeFormat', 'Locale', 'DisplayNames', 'DurationFormat', 'Segmenter'].map(name => {
               var ctor = Intl[name], proto = ctor.prototype;
               return ctor.name === name && proto.constructor === ctor &&
                      ctor.length === (name === 'Locale' ? 1 : name === 'DisplayNames' ? 2 : 0) &&
                      proto[Symbol.toStringTag] === 'Intl.' + name &&
                      ('supportedLocalesOf' in ctor) === (name !== 'Locale') &&
                      ('resolvedOptions' in proto) === (name !== 'Locale');
             }).every(Boolean)",
            "true",
        ),
        (
            "var target = Object.create(Intl.DateTimeFormat.prototype);
             var wrapped = Intl.DateTimeFormat.call(target, 'en', { timeZone: 'UTC' });
             [wrapped === target, wrapped.resolvedOptions().timeZone, wrapped.format === wrapped.format].join(',')",
            "true,UTC,true",
        ),
        (
            "var l = new Intl.Locale('en-Latn-GB-u-ca-gregory-co-phonebk-fw-fri-hc-h24-kf-upper-kn-nu-arab');
             [l.baseName, l.calendar, l.collation, l.firstDayOfWeek, l.hourCycle, l.caseFirst,
              l.numeric, l.numberingSystem, l.script, l.region, l.getWeekInfo().firstDay,
              l.getCalendars(), l.getCollations(), l.getHourCycles(), l.getNumberingSystems()].join('|')",
            "en-Latn-GB|gregory|phonebk|fri|h24|upper|true|arab|Latn|GB|5|gregory|phonebk|h24|arab",
        ),
        (
            "var log = [];
             var opts = new Proxy({ style: 'digital' }, { get(o, k) { log.push(k); return o[k] } });
             var d = new Temporal.Duration(0, 0, 0, 1, 2, 3, 4);
             var first = new Intl.DurationFormat('en', opts).format(d);
             var fields = log.join(',');
             log = [];
             [d.toLocaleString('en', opts) === first, fields === log.join(','),
              fields.startsWith('localeMatcher,numberingSystem,style,years,yearsDisplay,months')].join(',')",
            "true,true,true",
        ),
    ]);
}

#[test]
fn temporal_constructors_bind_their_own_brand_and_default_prototype() {
    check(&[(r#"
        const kinds = [
            ["Instant", 0n], ["Duration", 1], ["PlainDate", 2000, 3, 5], ["PlainTime", 6, 12],
            ["PlainDateTime", 2000, 3, 5], ["PlainYearMonth", 2000, 3], ["PlainMonthDay", 3, 5],
            ["ZonedDateTime", 0n, "UTC"]
        ];
        function rejects(f, message) {
            try { f(); } catch (e) { return e instanceof TypeError && e.message === message; }
            return false;
        }
        let other = new Temporal.PlainDate(2000, 1, 1);
        kinds.map(([name, ...args]) => {
            const C = Temporal[name], tag = "Temporal." + name;
            class Derived extends C {}
            const child = new Derived(...args), copy = C.from(child);
            const valid = C.name === name && Object.getPrototypeOf(child) === Derived.prototype
                && Object.getPrototypeOf(copy) === C.prototype && copy[Symbol.toStringTag] === tag
                && rejects(() => C(...args), tag + " requires 'new'")
                && rejects(() => copy.toLocaleString.call(other), "Incompatible " + tag + " receiver");
            other = child;
            return valid ? name : "failed";
        }).join()
    "#, "Instant,Duration,PlainDate,PlainTime,PlainDateTime,PlainYearMonth,PlainMonthDay,ZonedDateTime")]);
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

#[test]
fn temporal_field_reads_are_ordered_and_coerced_immediately() {
    check(&[
        (
            "var log = [];
             var values = { calendar: 'gregory', day: { valueOf() { log.push('coerce'); return 3 } },
                            month: 4, timeZone: 'UTC', year: 2020 };
             var watch = { get(obj, name) { log.push(name); return obj[name] } };
             var z = Temporal.ZonedDateTime.from(new Proxy(values, watch), new Proxy({}, watch));
             log.join(',')",
            "calendar,day,coerce,era,eraYear,hour,microsecond,millisecond,minute,month,monthCode,nanosecond,offset,second,timeZone,year,disambiguation,offset,overflow",
        ),
        (
            "var log = [];
             var z = Temporal.ZonedDateTime.from('2024-01-31T12:15:03[UTC]');
             var fields = new Proxy({ month: 2, second: 0 }, {
                 get(obj, name) { log.push(name); return obj[name] }
             });
             [z.with(fields).toString(), log.join(',')].join('|')",
            "2024-02-29T12:15:00+00:00[UTC]|calendar,timeZone,day,hour,microsecond,millisecond,minute,month,monthCode,nanosecond,offset,second,year",
        ),
        (
            "var log = [];
             var watch = { get(obj, name) { log.push(name); return obj[name] } };
             var date = new Proxy({ day: 1, monthCode: 'bad' }, watch);
             try { Temporal.PlainDate.from(date, new Proxy({}, watch)) }
             catch (error) { log.push(error.name) }
             log.join(',')",
            "calendar,day,month,monthCode,RangeError",
        ),
        (
            "var log = [];
             var watch = { get(obj, name) { log.push(name); return obj[name] } };
             Temporal.PlainYearMonth.from(new Proxy({ year: 2024, month: 2 }, watch));
             Temporal.PlainTime.from(new Proxy({ hour: 0 }, watch), new Proxy({}, watch));
             log.join(',')",
            "calendar,month,monthCode,year,hour,microsecond,millisecond,minute,nanosecond,second,overflow",
        ),
        (
            "var log = [];
             var watch = { get(obj, name) { log.push(name); return obj[name] } };
             var date = new Proxy({ day: 1, monthCode: 'M00', year: 2020 }, watch);
             try { Temporal.PlainDate.from(date, new Proxy({}, watch)) }
             catch (error) { log.push(error.name) }
             log.join(',')",
            "calendar,day,month,monthCode,year,overflow,RangeError",
        ),
        (
            "var dt = Temporal.PlainDateTime.from('2024-01-31T06:30');
             var md = Temporal.PlainMonthDay.from('02-28').with({ day: 29 });
             [dt.with({ monthCode: 'M02', minute: 0 }), md, md.with({ year: 2023 })].join('|')",
            "2024-02-29T06:00:00|02-29|02-28",
        ),
    ]);
}

#[test]
fn duration_record_coercion_and_unit_defaults() {
    check(&[
        (
            "var format = new Intl.DurationFormat('en');
             var calls = [v => Temporal.Duration.from(v).toString(),
                          v => new Temporal.Duration(1).with(v).toString(),
                          v => format.formatToParts(v).filter(p => p.type === 'integer').map(p => p.value).join(',')];
             calls.map(call => {
               var log = [];
               var bag = new Proxy({ days: 1, minutes: 2 }, {
                 get(obj, name) {
                   log.push(name);
                   if (name in obj) return { valueOf() { log.push('!' + name); return obj[name] } };
                 }
               });
               var result = call(bag);
               var expected = 'days,!days,hours,microseconds,milliseconds,minutes,!minutes,months,nanoseconds,seconds,weeks,years';
               return log.join(',') === expected ? result : log.join(',');
             }).join('|')",
            "P1DT2M|P1Y1DT2M|1,2",
        ),
        (
            "var format = new Intl.DurationFormat('en');
             [v => Temporal.Duration.from(v), v => new Temporal.Duration().with(v), v => format.format(v)]
               .map(call => {
                 try { call({ hours: 2.5, get minutes() { throw new Error('too late') } }) }
                 catch (e) { return e.name + ': ' + e.message }
               }).join('|')",
            "RangeError: Expected an integral finite number|RangeError: Expected an integral finite number|RangeError: Invalid duration field hours",
        ),
        (
            "[{ style: 'digital' }, { hours: 'numeric' }, { style: 'digital', hours: 'long' },
              { hours: 'numeric', minutes: 'short' }, { seconds: 'numeric', millisecondsDisplay: 'always' }]
               .map(options => {
                 try {
                   var r = new Intl.DurationFormat('en', options).resolvedOptions();
                   return [r.minutes, r.minutesDisplay, r.seconds, r.millisecondsDisplay].join(',');
                 } catch (e) { return e.name }
               }).join('|')",
            "2-digit,always,2-digit,auto|2-digit,auto,2-digit,auto|numeric,always,2-digit,auto|RangeError|RangeError",
        ),
        (
            "var compare = Temporal.Duration.compare;
             [compare('P1D', 'PT24H'),
              compare('P1D', 'PT24H', { relativeTo: '2021-03-14T00:00-05:00[America/New_York]' }),
              compare('P1M', 'P28D', { relativeTo: '2021-02-01' }),
              compare('P1M', 'P28D', { relativeTo: '2020-02-01' })].join(',')",
            "0,-1,0,1",
        ),
    ]);
}

#[test]
fn temporal_time_and_offset_grammars_preserve_annotation_rules() {
    check(&[
        (
            "[Temporal.PlainTime.from('T23:59:60.123456789[u-ca=unknown]'),
              Temporal.Instant.from('1970-01-01T000000+000000,000000001[u-ca=unknown]').epochNanoseconds,
              Temporal.PlainDate.from('2000-01-02[u-ca=islamicc][u-ca=unknown]').calendarId,
              new Temporal.PlainDate(2000, 1, 1).withCalendar('T12:34+0530[u-ca=gregory]').calendarId,
              Temporal.ZonedDateTime.from('1970-01-01T00:00+0530[+05:30]').epochMilliseconds].join('|')",
            "23:59:59.123456789|-1|islamic-civil|gregory|-19800000",
        ),
        (
            "[() => Temporal.Instant.from('1970-01-01T00:00+00:00:60'),
              () => Temporal.ZonedDateTime.from('1970-01-01[+05:30:00]'),
              () => Temporal.PlainDate.from('2000-01-02[u-ca=unknown][!u-ca=gregory]'),
              () => Temporal.PlainDate.from('2000-01-02[u-ca=unknown]!'),
              () => Temporal.PlainTime.from('1231')]
               .map(parse => { try { parse() } catch (e) { return e.message } }).join('|')",
            "Invalid UTC offset|Invalid offset time zone annotation|Duplicate critical calendar annotation|Trailing characters in ISO string|Ambiguous PlainTime string",
        ),
    ]);
}

#[test]
fn temporal_duration_totals_at_calendar_and_binary_boundaries() {
    check(&[
        (
            "var half = Temporal.Duration.from('PT12H');
             function days(relativeTo) { return half.total({ unit: 'day', relativeTo }) }
             [days('2024-11-03T01:30-04:00[America/New_York]'),
              days('2024-11-03T01:30-05:00[America/New_York]'),
              days('2024-03-10T00:00-05:00[America/New_York]') === 12 / 23].join('|')",
            "0.48|0.5|true",
        ),
        (
            "var month = Temporal.Duration.from('P1M15DT12H');
             ['2024-01-31', '2024-01-31T12:00[UTC]'].map(relativeTo => {
               var total = month.total({ unit: 'month', relativeTo });
               var weeks = Temporal.Duration.from('-P10DT12H').total({ unit: 'week', relativeTo });
               return [total, weeks].join(',');
             }).join('|')",
            "1.5,-1.5|1.5,-1.5",
        ),
        (
            "var from = Temporal.Duration.from;
             [from('PT9007199.254740993S').total('nanoseconds'),
              from('-PT9007199.254740995S').total('nanoseconds'),
              from('PT0.000000001S').total('hours') === 1 / 3600000000000,
              from('PT0.000000001S').negated().total('seconds') === -1e-9].join('|')",
            "9007199254740992|-9007199254740996|true|true",
        ),
        (
            "['ISO8601','GREGORY','islamicC','ethiopic-amete-alem'].map(cal =>
                 new Temporal.PlainDate(2024, 1, 31, cal).calendarId).join('|')",
            "iso8601|gregory|islamic-civil|ethioaa",
        ),
    ]);
}

#[test]
fn temporal_date_boundaries_and_difference_options() {
    check(&[
        (
            "[-8640000000000000, -62167219200000, -1, 0, 951782400000, 8640000000000000].every(ms => {
                 const d = new Date(ms);
                 const z = Temporal.Instant.fromEpochMilliseconds(ms).toZonedDateTimeISO('UTC');
                 return d.getUTCFullYear() === z.year && d.getUTCMonth() + 1 === z.month &&
                        d.getUTCDate() === z.day && Date.parse(d.toISOString()) === ms;
             })",
            "true",
        ),
        (
            "const gap = '2024-03-10T02:30[America/New_York]';
             const fold = '2024-11-03T01:30[America/New_York]';
             ['compatible', 'earlier', 'later', 'reject'].map(disambiguation => {
                 const read = text => Temporal.ZonedDateTime.from(text, { disambiguation });
                 try { return [read(gap).hour, read(fold).offset].join() }
                 catch (e) { return e.name }
             }).join('|')",
            "3,-04:00|1,-04:00|3,-05:00|RangeError",
        ),
        (
            "const a = new Temporal.PlainTime(), b = new Temporal.PlainTime(0, 1, 30);
             const i = new Temporal.Instant(0n), j = new Temporal.Instant(90000000000n);
             const opts = { smallestUnit: 'minute', roundingMode: 'ceil' };
             [a.until(b, opts), a.since(b, opts), i.until(j, opts), i.since(j, opts)].join()",
            "PT2M,-PT1M,PT2M,-PT1M",
        ),
        (
            "const from = new Temporal.PlainYearMonth(2021, 11), to = new Temporal.PlainYearMonth(2023, 2);
             [['year', 'month', 2], ['month', 'month', 4], ['year', 'year', 2]].map(
                 ([largestUnit, smallestUnit, roundingIncrement]) => {
                     const opts = { largestUnit, smallestUnit, roundingIncrement, roundingMode: 'halfExpand' };
                     return [from.until(to, opts), from.since(to, opts)].join()
                 }
             ).join('|')",
            "P1Y4M,-P1Y4M|P16M,-P16M|P2Y,-P2Y",
        ),
        (
            "const log = [], n = value => ({ valueOf() { log.push(value); return value } });
             try { new Temporal.PlainDateTime(2020, 3, 1, n(24), undefined, n(5), 0, n(1), n(2), null) }
             catch (e) { log.push(e.name) }
             log.join()",
            "24,5,1,2,TypeError",
        ),
        (
            "const i = new Temporal.Instant(0n), log = [];
             const opts = new Proxy({ largestUnit: 'month', smallestUnit: 'day' }, {
                 get(obj, name) { log.push(name); return obj[name] }
             });
             try { i.since(i, opts) } catch (e) { log.push(e.message) }
             try { i.round({}) } catch (e) { log.push(e.message) }
             log.join()",
            "largestUnit,roundingIncrement,roundingMode,smallestUnit,largestUnit not allowed,Missing required option 'smallestUnit'",
        ),
    ]);
}

#[test]
fn temporal_rounding_shared_boundaries_and_limits() {
    check(&[
        (
            "var log = [];
             var options = new Proxy({ smallestUnit: 'minute', roundingMode: 'halfEven' }, {
                 get(obj, name) { log.push(name); return obj[name] }
             });
             var t = Temporal.PlainTime.from('06:02:30').round(options);
             [t, log.join(',')].join('|')",
            "06:02:00|roundingIncrement,roundingMode,smallestUnit",
        ),
        (
            "var d = new Temporal.Duration(0, 0, 0, 15, 12);
             var start = Temporal.PlainDate.from('2024-01-01');
             var z = Temporal.ZonedDateTime.from('2024-01-01T00:00[UTC]');
             function months(mode, relativeTo) {
                 return d.round({ smallestUnit: 'month', roundingMode: mode, relativeTo }).months
             }
             [months('halfExpand', start), months('halfEven', start),
              months('halfExpand', z), months('halfEven', z)].join(',')",
            "1,0,1,0",
        ),
        (
            "var instant = Temporal.Instant.from('2024-01-01T15:40Z');
             var opts = { smallestUnit: 'hour', roundingIncrement: 24 };
             var out = [instant.round(opts).toString()];
             try { new Temporal.PlainTime(15, 40).round(opts) } catch (e) { out.push(e.name) }
             try { instant.round('day') } catch (e) { out.push(e.name) }
             out.join('|')",
            "2024-01-02T00:00:00Z|RangeError|RangeError",
        ),
        (
            "var start = Temporal.ZonedDateTime.from('2024-03-10T00:00[America/New_York]');
             var end = Temporal.ZonedDateTime.from('2024-03-10T12:30[America/New_York]');
             var options = { largestUnit: 'day', smallestUnit: 'day', roundingMode: 'halfExpand' };
             [start.until(end, options), end.until(start, options),
              start.until(end.subtract({ minutes: 1 }), options),
              start.until(end, { largestUnit: 'hour' })].join('|')",
            "P1D|-P1D|PT0S|PT11H30M",
        ),
    ]);
}

/// Dates, ranges and zone names in the words and order of each locale.
#[test]
fn w7_intl_dates_by_locale() {
    check(&[
        (
            "var d = Date.UTC(2025, 6, 5, 15, 4, 9);
             ['en-US', 'en-GB', 'nl-NL', 'de-DE', 'fr-FR', 'es-ES', 'it-IT', 'pt-BR', 'ru-RU', 'pl-PL', 'sv-SE', 'da-DK',
              'tr-TR', 'uk-UA', 'he-IL', 'ar-EG', 'ja-JP', 'zh-CN', 'ko-KR']
               .map(l => new Intl.DateTimeFormat(l, { dateStyle: 'full', timeStyle: 'short', timeZone: 'Europe/Amsterdam' }).format(d)).join('|')",
            "Saturday, July 5, 2025 at 5:04 PM|Saturday, 5 July 2025 at 17:04|zaterdag 5 juli 2025 om 17:04|Samstag, 5. Juli 2025 um 17:04|samedi 5 juillet 2025 à 17:04|sábado, 5 de julio de 2025, 17:04|sabato 5 luglio 2025 alle ore 17:04|sábado, 5 de julho de 2025 às 17:04|суббота, 5 июля 2025 г. в 17:04|sobota, 5 lipca 2025 17:04|lördag 5 juli 2025 kl. 17:04|lørdag den 5. juli 2025 kl. 17.04|5 Temmuz 2025 Cumartesi 17:04|субота, 5 липня 2025 р. о 17:04|יום שבת, 5 ביולי 2025 בשעה 17:04|السبت، ٥ يوليو ٢٠٢٥ في ٥:٠٤ م|2025年7月5日土曜日 17:04|2025年7月5日星期六 17:04|2025년 7월 5일 토요일 오후 5:04",
        ),
        (
            "var d = Date.UTC(2025, 6, 5, 15, 4, 9);
             ['en-US', 'en-GB', 'de-DE', 'ja-JP'].map(l => [
               new Intl.DateTimeFormat(l, { timeZone: 'UTC' }).format(d),
               new Intl.DateTimeFormat(l, { month: 'short', day: 'numeric', weekday: 'short', timeZone: 'UTC' }).format(d),
               new Intl.DateTimeFormat(l, { year: 'numeric', month: 'long', timeZone: 'UTC' }).format(d),
               new Intl.DateTimeFormat(l, { hour: 'numeric', minute: '2-digit', timeZone: 'UTC' }).format(d)].join(' / ')).join('|')",
            "7/5/2025 / Sat, Jul 5 / July 2025 / 3:04 PM|05/07/2025 / Sat 5 Jul / July 2025 / 15:04|5.7.2025 / Sa., 5. Juli / Juli 2025 / 15:04|2025/7/5 / 7月5日(土) / 2025年7月 / 15:04",
        ),
        (
            "var d = Date.UTC(2025, 6, 5, 15, 4, 9);
             ['en-US', 'nl-NL', 'fr-FR', 'ko-KR'].map(l => [
               new Intl.DateTimeFormat(l, { dateStyle: 'long', timeZone: 'UTC' }).formatRange(d, d + 3 * 864e5),
               new Intl.DateTimeFormat(l, { hour: 'numeric', minute: 'numeric', timeZone: 'UTC' }).formatRange(d, d + 36e5)].join(' / ')).join('|')",
            "July 5\u{2009}–\u{2009}8, 2025 / 3:04\u{2009}–\u{2009}4:04 PM|5–8 juli 2025 / 15:04–16:04|5–8 juillet 2025 / 15:04\u{2009}–\u{2009}16:04|2025년 7월 5일~8일 / 오후 3:04~4:04",
        ),
        (
            "var d = Date.UTC(2025, 6, 5, 15, 4, 9);
             ['short', 'long', 'shortOffset', 'longOffset', 'shortGeneric', 'longGeneric'].map(timeZoneName =>
               ['en-US', 'de-DE'].map(l => new Intl.DateTimeFormat(l, { timeZone: 'America/Los_Angeles', timeZoneName }).format(d)).join(' / ')).join('|')",
            "7/5/2025, PDT / 5.7.2025, GMT-7|7/5/2025, Pacific Daylight Time / 5.7.2025, Nordamerikanische Westküsten-Sommerzeit|7/5/2025, GMT-7 / 5.7.2025, GMT-7|7/5/2025, GMT-07:00 / 5.7.2025, GMT-07:00|7/5/2025, PT / 5.7.2025, Los Angeles (Ortszeit)|7/5/2025, Pacific Time / 5.7.2025, Nordamerikanische Westküstenzeit",
        ),
        (
            "var d = Date.UTC(2025, 6, 5, 15, 4, 9);
             ['buddhist', 'japanese', 'roc', 'hebrew', 'islamic-umalqura', 'persian', 'chinese'].map(calendar =>
               new Intl.DateTimeFormat('en-US', { calendar, dateStyle: 'medium', timeZone: 'UTC' }).format(d)).join('|')",
            "Jul 5, 2568 BE|Jul 5, 7 Reiwa|Jul 5, 114 Minguo|9 Tamuz 5785|Muh. 10, 1447 AH|Tir 14, 1404 AP|Mo6 11, 2025",
        ),
        (
            "var d = Date.UTC(2025, 6, 5, 15, 4, 9);
             ['en-US', 'de-DE', 'es-ES', 'ru-RU', 'zh-CN'].map(l => [
               new Intl.DateTimeFormat(l, { month: 'short', day: '2-digit', timeZone: 'UTC' }).formatRange(d, d + 40 * 864e5),
               new Intl.DateTimeFormat(l, { weekday: 'short', hour: '2-digit', minute: 'numeric', timeZone: 'UTC' }).formatRange(d, d + 864e5),
               new Intl.DateTimeFormat(l, { hour: 'numeric', minute: 'numeric', timeZone: 'UTC' }).formatRange(d, d + 400 * 864e5),
               new Intl.DateTimeFormat(l, { year: 'numeric', timeZone: 'UTC' }).formatRange(d, d + 864e5)].join(' / ')).join('|')",
            "Jul 5\u{2009}–\u{2009}Aug 14 / 5 Sat, 3:04 PM\u{2009}–\u{2009}6 Sun, 3:04 PM / 7/5/2025, 3:04 PM\u{2009}–\u{2009}8/9/2026, 3:04 PM / 2025|5. Juli\u{2009}–\u{2009}14. Aug. / Sa., 5., 15:04\u{2009}–\u{2009}So., 6., 15:04 / 5.7.2025, 15:04\u{2009}–\u{2009}9.8.2026, 15:04 / 2025|5 jul\u{2009}–\u{2009}14 ago / sáb 5, 15:04\u{2009}–\u{2009}dom 6, 15:04 / 5/7/2025, 15:04\u{2009}–\u{2009}9/8/2026, 15:04 / 2025|5 июл. – 14 авг. / сб, 5, 15:04 – вс, 6, 15:04 / 05.07.2025, 15:04 – 09.08.2026, 15:04 / 2025|7/5 – 8/14 / 5日周六 15:04 – 6日周日 15:04 / 2025/7/5 15:04 – 2026/8/9 15:04 / 2025年",
        ),
        (
            "[['en-US', { hour: 'numeric', month: 'long' }], ['en-US', { minute: 'numeric', fractionalSecondDigits: 2 }], ['pt-BR', { year: 'numeric', month: 'long' }],
              ['zh-TW', { month: 'narrow', day: 'numeric' }], ['en-US', { weekday: 'short', era: 'long', timeZoneName: 'longGeneric' }], ['de-DE', { timeStyle: 'short' }]].map(([l, o]) => {
               var r = new Intl.DateTimeFormat(l, { ...o, timeZone: 'UTC' }).resolvedOptions();
               return Object.keys(r).slice(4).map(k => k + ':' + r[k]).join(' '); }).join('|')",
            "hourCycle:h12 hour12:true month:long hour:numeric|minute:2-digit second:2-digit fractionalSecondDigits:2|year:numeric month:long day:numeric|month:numeric day:numeric|weekday:short era:long timeZoneName:longGeneric|hourCycle:h23 hour12:false timeStyle:short",
        ),
        (
            "var d = Date.UTC(2025, 6, 5, 15, 4, 9);
             ['en-US', 'fr-FR', 'th-TH'].map(l => [{ era: 'short', hour: 'numeric', minute: 'numeric' }, { era: 'long', weekday: 'long', month: 'long' },
               { hour: 'numeric', second: 'numeric' }, { year: '2-digit', day: 'numeric' }].map(o =>
               new Intl.DateTimeFormat(l, { ...o, timeZone: 'UTC' }).format(d)).join(' / ')).join('|')",
            "AD, 3:04 PM / Anno Domini (month: July) / 3 PM (second: 9) / 5 25|ap. J.-C. 15:04 / après Jésus-Christ (mois: juillet) / 15 h (seconde: 9) / 25 5|พ.ศ. 15:04 / พุทธศักราช (เดือน: กรกฎาคม) / 15 (วินาที: 9) / พ.ศ. 68 5",
        ),
        (
            "[new Intl.DateTimeFormat('en-DK').format(0).includes('/'), new Intl.DateTimeFormat('es-PE').resolvedOptions().locale,
              new Intl.DateTimeFormat('pt-AO', { dateStyle: 'long', timeZone: 'UTC' }).format(0)].join('|')",
            "true|es-PE|1 de janeiro de 1970",
        ),
    ]);
}

#[test]
fn currency_names_keep_local_plural_forms() {
    check(&[(
        "function names(locale, currency, counts) {
           var fmt = new Intl.NumberFormat(locale, { style: 'currency', currency,
             currencyDisplay: 'name', maximumFractionDigits: 0 });
           return counts.map(n => fmt.formatToParts(n).find(p => p.type === 'currency').value).join('/');
         }
         [names('fr-CA', 'USD', [1, 2]), names('ru', 'USD', [1, 2, 5]),
          names('de-AT', 'EUR', [2]), names('ko', 'SLL', [1])].join('|')",
        "dollar des États-Unis/dollars des États-Unis|доллар США/доллара США/долларов США|Euro|시에라리온 리온(1964~2022)",
    )]);
}

/// Separators, currencies, units and compact forms of each locale.
#[test]
fn w7_intl_numbers_by_locale() {
    check(&[
        (
            "['mathbold', 'hanidec', 'deva'].map(numberingSystem =>
                new Intl.NumberFormat('en', { numberingSystem, useGrouping: false }).format(1234567890)).join('|')",
            "𝟏𝟐𝟑𝟒𝟓𝟔𝟕𝟖𝟗𝟎|一二三四五六七八九〇|१२३४५६७८९०",
        ),
        (
            "['en-US', 'de-DE', 'de-CH', 'fr-FR', 'es-ES', 'pl-PL', 'pt-PT', 'en-IN', 'ar-EG', 'fa-IR'].map(l => [
               new Intl.NumberFormat(l).format(-1234567.891), new Intl.NumberFormat(l).format(1234),
               new Intl.NumberFormat(l, { style: 'percent' }).format(0.256)].join(' / ')).join('|')",
            "-1,234,567.891 / 1,234 / 26%|-1.234.567,891 / 1.234 / 26\u{a0}%|-1'234'567.891 / 1'234 / 26%|-1\u{202f}234\u{202f}567,891 / 1\u{202f}234 / 26\u{a0}%|-1.234.567,891 / 1234 / 26\u{a0}%|-1\u{a0}234\u{a0}567,891 / 1234 / 26%|-1\u{a0}234\u{a0}567,891 / 1234 / 26%|-12,34,567.891 / 1,234 / 26%|\u{61c}-١٬٢٣٤٬٥٦٧٫٨٩١ / ١٬٢٣٤ / ٢٦٪\u{61c}|\u{200e}−۱٬۲۳۴٬۵۶۷٫۸۹۱ / ۱٬۲۳۴ / ۲۶٪",
        ),
        (
            "['en-US', 'nl-NL', 'de-DE', 'ja-JP', 'pt-BR', 'tr-TR'].map(l => ['symbol', 'code', 'name'].map(currencyDisplay =>
               new Intl.NumberFormat(l, { style: 'currency', currency: 'EUR', currencyDisplay }).format(-1234.5)).join(' / ')).join('|')",
            "-€1,234.50 / -EUR\u{a0}1,234.50 / -1,234.50 euros|€\u{a0}-1.234,50 / EUR\u{a0}-1.234,50 / -1.234,50 euro|-1.234,50\u{a0}€ / -1.234,50\u{a0}EUR / -1.234,50 Euro|-€1,234.50 / -EUR\u{a0}1,234.50 / -1,234.50ユーロ|-€\u{a0}1.234,50 / -EUR\u{a0}1.234,50 / -1.234,50 Euros|-€1.234,50 / -EUR\u{a0}1.234,50 / -€1.234,50 Euro",
        ),
        (
            "['en-US', 'de-DE', 'fr-FR', 'es-ES', 'ja-JP', 'zh-CN', 'ru-RU'].map(l => ['short', 'long'].map(compactDisplay =>
               [999, 1234, 1e6, 23456789].map(n => new Intl.NumberFormat(l, { notation: 'compact', compactDisplay }).format(n)).join(' ')).join(' / ')).join('|')",
            "999 1.2K 1M 23M / 999 1.2 thousand 1 million 23 million|999 1234 1\u{a0}Mio. 23\u{a0}Mio. / 999 1,2 Tausend 1 Million 23 Millionen|999 1,2\u{a0}k 1\u{a0}M 23\u{a0}M / 999 1,2 millier 1 million 23 millions|999 1,2\u{a0}mil 1\u{a0}M 23\u{a0}M / 999 1,2 mil 1 millón 23 millones|999 1234 100万 2346万 / 999 1234 100万 2346万|999 1234 100万 2346万 / 999 1234 100万 2346万|999 1,2\u{a0}тыс. 1\u{a0}млн 23\u{a0}млн / 999 1,2 тысячи 1 миллион 23 миллиона",
        ),
        (
            "['en-US', 'de-DE', 'ru-RU', 'ko-KR'].map(l => ['kilometer-per-hour', 'celsius', 'megabyte'].map(unit =>
               ['short', 'long'].map(unitDisplay => new Intl.NumberFormat(l, { style: 'unit', unit, unitDisplay }).format(3)).join(' ')).join(' / ')).join('|')",
            "3 km/h 3 kilometers per hour / 3°C 3 degrees Celsius / 3 MB 3 megabytes|3 km/h 3 Kilometer pro Stunde / 3 °C 3 Grad Celsius / 3 MB 3 Megabyte|3 км/ч 3 километра в час / 3 °C 3 градуса Цельсия / 3 МБ 3 мегабайта|3km/h 시속 3킬로미터 / 3°C 섭씨 3도 / 3MB 3메가바이트",
        ),
        (
            "[new Intl.NumberFormat('en-US', { style: 'currency', currency: 'USD', currencySign: 'accounting' }).format(-5),
              new Intl.NumberFormat('en-US', { notation: 'scientific' }).format(123456), new Intl.NumberFormat('sv-SE', { signDisplay: 'always' }).format(5),
              new Intl.NumberFormat('en-US', { style: 'currency', currency: 'USD', notation: 'compact' }).format(1500)].join('|')",
            "($5.00)|1.235E5|+5|$1.5K",
        ),
        (
            "['en-US', 'da-DK', 'fr-CH', 'es-MX'].map(l => [
               new Intl.NumberFormat(l, { style: 'percent', notation: 'compact' }).format(606),
               new Intl.NumberFormat(l, { style: 'unit', unit: 'percent' }).format(5),
               new Intl.NumberFormat(l, { style: 'unit', unit: 'percent-per-second', notation: 'compact' }).format(5)].join(' / ')).join('|')",
            "61K% / 5% / 5%/s|61\u{a0}t pct. / 5\u{a0}% / 5 pct./sek.|61\u{a0}k % / 5% / 5 %/s|61\u{a0}k\u{a0}% / 5% / 5\u{a0}%/s",
        ),
        (
            "[['hu-HU', 'HUF'], ['id-ID', 'IDR'], ['de-AT', 'EUR'], ['fr-CH', 'CHF'], ['he-IL', 'CNY'], ['ja-JP', 'JPY'], ['ar-EG', 'KWD']].map(([l, currency]) =>
               new Intl.NumberFormat(l, { style: 'currency', currency }).format(1234567.5))
               .concat(new Intl.NumberFormat('en-IN', { style: 'currency', currency: 'INR', currencySign: 'accounting' }).format(-1234567)).join('|')",
            "1\u{a0}234\u{a0}568\u{a0}Ft|Rp\u{a0}1.234.568|€\u{a0}1.234.567,50|1'234'567.50\u{a0}CHF|\u{200f}1,234,567.50\u{a0}\u{200f}\u{200e}CN¥\u{200e}|￥1,234,568|\u{200f}١٬٢٣٤٬٥٦٧٫٥٠٠\u{a0}د.ك.\u{200f}|(₹1,234,567.00)",
        ),
        (
            "var range = (l, a, b, o) => new Intl.NumberFormat(l, o).formatRange(a, b);
             [range('en-US', 0, -5), range('en-US', 5, -5, { signDisplay: 'never' }), range('en-US', 999, 1000, { notation: 'compact' }),
              range('en-US', 3, 5, { style: 'currency', currency: 'USD' }), range('de-DE', 3, 5, { style: 'currency', currency: 'EUR' }),
              range('en-US', 2.9, 3.1, { style: 'currency', currency: 'EUR', maximumFractionDigits: 0 }), range('de-DE', 1, 1), range('fr-FR', 1, 1),
              range('ja-JP', 1, 1), range('he-IL', -1, -1), range('ar-EG', -3, 5), range('nl-NL', 0, 1, { style: 'unit', unit: 'day', unitDisplay: 'long' }),
              range('ru-RU', 1, 2, { style: 'unit', unit: 'day', unitDisplay: 'long' }), range('en-US', 1, 2, { style: 'percent' })].join('|')",
            "0–-5|5–5|999–1K|$3.00 – $5.00|3,00–5,00\u{a0}€|~€3|≈1|≃1|約1|~\u{200e}-1|\u{61c}-٣ – ٥|0-1 dag|1–2 дня|100% – 200%",
        ),
        (
            "new Intl.NumberFormat('en-US', { style: 'currency', currency: 'EUR' }).formatRangeToParts(3, 5).map(p => p.type + ':' + p.value + ':' + p.source).join('|')",
            "currency:€:startRange|integer:3:startRange|decimal:.:startRange|fraction:00:startRange|literal: – :shared|currency:€:endRange|integer:5:endRange|decimal:.:endRange|fraction:00:endRange",
        ),
    ]);
}

/// Plural rules, relative times, lists and display names.
#[test]
fn w7_intl_words_by_locale() {
    check(&[
        (
            "['en-US', 'pl-PL', 'ar-EG', 'ru-RU', 'fr-FR', 'he-IL', 'cs-CZ'].map(l =>
               [0, 1, 2, 3, 5, 11, 1.5, 1e6].map(n => new Intl.PluralRules(l).select(n)).join(' ')).join('|')",
            "other one other other other other other other|many one few few many many other many|zero one two few few many other other|many one few few many many other many|one one other other other other one many|other one two other other other other other|other one few few other other many other",
        ),
        (
            "['fr-FR', 'pl-PL', 'es-ES'].map(l => [1, 7600, 1e6, 5e6].map(n => new Intl.PluralRules(l, { notation: 'compact' }).select(n)).join(' ')).join('|')",
            "one other many many|one many many many|one other many many",
        ),
        (
            "['da-DK', 'en-US', 'fi-FI'].map(l => [new Intl.DurationFormat(l, { style: 'digital' }).format({ hours: 1, minutes: 2, seconds: 3 }),
               new Intl.RelativeTimeFormat(l, { numeric: 'auto' }).format(-1.001, 'day'), new Intl.RelativeTimeFormat(l).format(0.0005, 'hour')].join(' / ')).join('|')",
            "1.02.03 / i går / om 0 timer|1:02:03 / yesterday / in 0 hours|1.02.03 / eilen / 0 tunnin päästä",
        ),
        (
            "['en-US', 'it-IT', 'sv-SE', 'uk-UA'].map(l => [1, 2, 3, 4, 11, 21].map(n => new Intl.PluralRules(l, { type: 'ordinal' }).select(n)).join(' '))
               .concat(new Intl.PluralRules('en-US').resolvedOptions().locale).join('|')",
            "one two few other other one|other other other other many other|one one other other other one|other other few other other other|en",
        ),
        (
            "['en-US', 'nl-NL', 'fr-FR', 'pl-PL', 'ja-JP'].map(l => [
               new Intl.RelativeTimeFormat(l).format(-3, 'day'), new Intl.RelativeTimeFormat(l, { numeric: 'auto' }).format(-1, 'day'),
               new Intl.RelativeTimeFormat(l, { numeric: 'auto' }).format(1, 'year'), new Intl.RelativeTimeFormat(l, { style: 'short' }).format(2, 'month'),
               new Intl.RelativeTimeFormat(l, { style: 'narrow' }).format(-5, 'minute')].join(' / ')).join('|')",
            "3 days ago / yesterday / next year / in 2 mo. / 5m ago|3 dagen geleden / gisteren / volgend jaar / over 2 maanden / 5 min. geleden|il y a 3 jours / hier / l’année prochaine / dans 2 m. / -5 min|3 dni temu / wczoraj / w przyszłym roku / za 2 mies. / 5 min temu|3 日前 / 昨日 / 来年 / 2 か月後 / 5分前",
        ),
        (
            "['en-US', 'en-GB', 'de-DE', 'es-ES', 'zh-CN', 'he-IL'].map(l => ['conjunction', 'disjunction', 'unit'].map(type =>
               new Intl.ListFormat(l, { type }).format(['a', 'b', 'ieri'])).join(' / ')).join('|')",
            "a, b, and ieri / a, b, or ieri / a, b, ieri|a, b and ieri / a, b or ieri / a, b, ieri|a, b und ieri / a, b oder ieri / a, b und ieri|a, b e ieri / a, b o ieri / a, b e ieri|a、b和ieri / a、b或ieri / abieri|a, b ו-ieri / a, b או ieri / a, b ו-ieri",
        ),
        (
            "['nl-NL', 'fr-FR', 'ja-JP', 'ru-RU'].map(l => [['language', 'pt-BR'], ['region', 'US'], ['script', 'Cyrl'], ['currency', 'GBP'],
               ['calendar', 'hebrew'], ['dateTimeField', 'weekday']].map(([type, code]) => new Intl.DisplayNames(l, { type }).of(code)).join(' / ')).join('|')",
            "Portugees (Brazilië) / Verenigde Staten / Cyrillisch / Britse pond / Hebreeuwse kalender / dag van de week|portugais brésilien / États-Unis / cyrillique / livre sterling / calendrier hébraïque / jour de la semaine|ポルトガル語 (ブラジル) / アメリカ合衆国 / キリル文字 / 英国ポンド / ユダヤ暦 / 曜日|бразильский португальский / Соединенные Штаты / кириллица / британский фунт стерлингов / еврейский календарь / день недели",
        ),
        (
            "['en-US', 'de-DE', 'ja-JP'].map(l => ['long', 'short', 'narrow'].map(style =>
               new Intl.DurationFormat(l, { style }).format({ days: 1, hours: 2, minutes: 30 })).join(' / ')).join('|')",
            "1 day, 2 hours, 30 minutes / 1 day, 2 hr, 30 min / 1d 2h 30m|1 Tag, 2 Stunden und 30 Minuten / 1 Tg., 2 Std. und 30 Min. / 1 T, 2h und 30 Min.|1 日 2 時間 30 分 / 1 日 2 時間 30 分 / 1d2h30m",
        ),
        (
            "['en', 'de', 'fr', 'ru', 'ar', 'pl', 'ro', 'cy', 'sl', 'lv', 'ka'].map(l =>
               [[0, 1], [1, 2], [2, 1], [1, 5], [5, 6], [0, 2]].map(([a, b]) => new Intl.PluralRules(l).selectRange(a, b)).join(' ')).join('|')",
            "other other other other other other|one other one other other other|one other other other other other|one few one many many few|zero other other few few zero|one few other many many few|few few few few few few|one two other other many two|few two few other other two|one other one other other other|other one other one other other",
        ),
        (
            "['zh-CN', 'en-US'].map(l => new Intl.DurationFormat(l).formatToParts({ hours: 1, minutes: 2 }).map(p => p.type + ':' + p.value + ':' + p.unit).join(' ')).join('|')",
            "integer:1:hour unit:小时:hour integer:2:minute unit:分钟:minute|integer:1:hour literal: :hour unit:hr:hour literal:, :undefined integer:2:minute literal: :minute unit:min:minute",
        ),
        (
            "['NumberFormat', 'DateTimeFormat', 'ListFormat', 'Collator', 'PluralRules', 'Segmenter'].map(k => new Intl[k]('nb-NO').resolvedOptions().locale).join()",
            "nb,nb,nb,nb-NO,nb,nb-NO",
        ),
    ]);
}

#[test]
fn intl_overrides_legacy_receivers_and_ranges() {
    check(&[
        (
            "var locale = 'de-u-co-phonebk-kf-upper-kn';
             [{}, { collation: 'PHONEBK', caseFirst: 'upper', numeric: true },
              { collation: 'emoji', caseFirst: 'lower', numeric: false }, { usage: 'search' }]
               .map(opts => {
                 var c = new Intl.Collator(locale, opts);
                 var o = c.resolvedOptions();
                 return [o.locale, o.collation, o.caseFirst, o.numeric, c.compare === c.compare].join(' ');
               }).join('|')",
            "de-u-co-phonebk-kf-upper-kn phonebk upper true true|de-u-co-phonebk-kf-upper-kn phonebk upper true true|de emoji lower false true|de-u-kf-upper-kn default upper true true",
        ),
        (
            "var n = Intl.NumberFormat.call(Object.create(Intl.NumberFormat.prototype), 'en');
             var out = [n.format === n.format, n.format(3)];
             try { n.formatRange(1, 2) } catch (e) { out.push(e.name) }
             var d = new Intl.DateTimeFormat('en', { timeZone: 'UTC', day: 'numeric', month: 'long' });
             var parts = d.formatRangeToParts(0, 86400000);
             out.push(parts.map(p => p.value).join('') === d.formatRange(0, 86400000));
             out.push([...new Set(parts.map(p => p.source))].sort().join(','));
             out.join('|')",
            "true|3|TypeError|true|endRange,shared,startRange",
        ),
        (
            "var order = [];
             var opts = new Proxy({ numberingSystem: 'ARAB' }, {
               get(o, k) { order.push(k); return o[k] }
             });
             var dt = new Intl.DateTimeFormat('en', opts).resolvedOptions().numberingSystem;
             var first = order.slice(0, 4);
             var nf = new Intl.NumberFormat('en', opts).resolvedOptions().numberingSystem;
             [dt, nf, first].join('|')",
            "arab|latn|localeMatcher,calendar,numberingSystem,hour12",
        ),
    ]);
}

/// The order of strings: accents, case, punctuation, numbers, and the letters of each language.
#[test]
fn w7_intl_collation() {
    check(&[
        (
            "var words = ['z', 'a', 'Z', 'A', 'ä', 'é', 'e', 'ø', 'o', '_', '-', '10', '2', 'ß', 'ss', '中', 'あ', 'ñ', 'n', 'co-op', 'coop', 'CO-OP'];
             [['en'], ['en', { numeric: true }], ['en', { caseFirst: 'upper' }], ['en', { ignorePunctuation: true }], ['sv'], ['da'], ['ja'], ['zh']]
               .map(a => words.slice().sort(new Intl.Collator(...a).compare).join(' ')).join('|')",
            "_ - 10 2 a A ä co-op CO-OP coop e é n ñ o ø ss ß z Z あ 中|_ - 2 10 a A ä co-op CO-OP coop e é n ñ o ø ss ß z Z あ 中|_ - 10 2 A a ä CO-OP co-op coop e é n ñ o ø ss ß Z z あ 中|_ - 10 2 a A ä co-op coop CO-OP e é n ñ o ø ss ß z Z あ 中|_ - 10 2 a A co-op CO-OP coop e é n ñ o ss ß z Z ä ø あ 中|_ - 10 2 A a CO-OP co-op coop e é n ñ o ss ß Z z ä ø あ 中|_ - 10 2 a A ä co-op CO-OP coop e é n ñ o ø ss ß z Z あ 中|_ - 10 2 中 a A ä co-op CO-OP coop é e n ñ o ø ss ß z Z あ",
        ),
        (
            "var sorted = (l, text) => text.split(' ').sort(new Intl.Collator(l).compare).join(' ');
             [sorted('cs', 'i h ch c d cz'), sorted('hu', 'cz cs c d dz dzs dy'), sorted('es', 'nz ñ o n'), sorted('tr', 'i ı j h I İ'),
              sorted('lt', 'y i j k'), sorted('et', 's z ž t u w õ'), sorted('vi', 'a á à ả ã ạ ă â b'), sorted('uk', 'г ґ д a'), sorted('fr-CA', 'cote côte coté côté'),
              sorted('fr', 'cote côte coté côté'), sorted('th', 'เก กา ก'), sorted('ko', '나 가 一 a 각'), sorted('ja', 'ハハ はは ばば ハー 日 亜'),
              sorted('zh', '中 一 阿 学'), sorted('zh-Hant', '中 一 阿 學'), sorted('de-u-co-phonebk', 'af ä ad'), sorted('ar', 'ب ا آ ت ة')].join('|')",
            "c cz d h ch i|c cz cs d dy dz dzs|n nz ñ o|h ı I i İ j|i y j k|s z ž t u w õ|a à ả ã á ạ ă â b|г ґ д a|cote côte coté côté|cote coté côte côté|ก กา เก|가 각 나 一 a|ハー ハハ はは ばば 亜 日|阿 学 一 中|一 中 阿 學|ad ä af|ا آ ب ة ت",
        ),
        (
            "var same = (l, a, b, sensitivity, usage) => new Intl.Collator(l, { sensitivity, usage }).compare(a, b);
             [same('en', 'a', 'Á', 'base'), same('en', 'a', 'á', 'accent'), same('en', 'a', 'A', 'accent'), same('en', 'a', 'á', 'case'), same('en', 'a', 'A', 'case'),
              same('en', 'ß', 'ss', 'base'), same('de', 'ä', 'ae', 'base'), same('sv', 'ä', 'a', 'base'), same('da', 'aa', 'å', 'base'), same('en', 'e\\u0301', 'é'),
              same('en', 'x²', 'x2', 'base'), same('cs', 'č', 'c', 'base', 'search'), same('ja', 'カ', 'か', 'variant'),
              new Intl.Collator('en', { numeric: true }).compare('x१२', 'x9'), 'résumé'.localeCompare('resume'), 'a'.localeCompare('B')].join()",
            "0,-1,0,0,-1,0,-1,1,0,0,0,0,0,1,1,-1",
        ),
        (
            "['en-GB', 'fr-CA', 'da', 'th', 'zh', 'zh-TW', 'de-u-co-phonebk-kn', 'es-ES-u-co-phonebk'].map(l => {
               var o = new Intl.Collator(l).resolvedOptions(); return [o.locale, o.collation, o.caseFirst, o.numeric, o.ignorePunctuation].join(' '); }).join('|')",
            "en default false false false|fr-CA default false false false|da default upper false false|th default false false true|zh pinyin false false false|zh-TW stroke false false false|de-u-co-phonebk-kn phonebk false true false|es default false false false",
        ),
    ]);
}

/// Zones with rules that lasted a few years, and those that no longer change their clocks.
#[test]
fn w7_intl_time_zones() {
    check(&[
        (
            "var at = (timeZone, t) => new Intl.DateTimeFormat('en-US', { timeZone, hour: 'numeric', timeZoneName: 'longOffset' })
               .formatToParts(Date.parse(t)).find(p => p.type === 'timeZoneName').value.slice(3);
             [['Europe/Moscow', '2012-07-01T00:00Z'], ['Europe/Moscow', '2026-07-01T00:00Z'], ['Africa/Cairo', '2026-07-01T00:00Z'], ['Africa/Casablanca', '2030-01-10T00:00Z'],
              ['America/Sao_Paulo', '2018-12-01T00:00Z'], ['America/Sao_Paulo', '2030-12-01T00:00Z'], ['Asia/Tehran', '2021-07-01T00:00Z'], ['Asia/Tehran', '2026-07-01T00:00Z'],
              ['America/Mexico_City', '2021-07-01T00:00Z'], ['America/Mexico_City', '2026-07-01T00:00Z'], ['Europe/Amsterdam', '2049-07-01T00:00Z'], ['Asia/Kolkata', '2026-07-01T00:00Z']]
               .map(a => at(...a)).join()",
            "+04:00,+03:00,+03:00,+00:00,-02:00,-03:00,+04:30,+03:30,-05:00,-06:00,+02:00,+05:30",
        ),
        (
            "['Europe/Jersey', 'Antarctica/Troll', 'Europe/London', 'Australia/Sydney'].map(timeZone => [2030, 2050].map(y =>
               new Intl.DateTimeFormat('en-US', { timeZone, year: 'numeric', timeZoneName: 'long' }).format(Date.UTC(y, 6, 10))).join(' / ')).join('|')",
            "2030, GMT+01:00 / 2050, GMT+01:00|2030, GMT+02:00 / 2050, GMT+02:00|2030, British Summer Time / 2050, British Summer Time|2030, Australian Eastern Standard Time / 2050, Australian Eastern Standard Time",
        ),
        (
            "[new Intl.DateTimeFormat('ja-JP', { timeStyle: 'full', timeZone: 'America/New_York' }).formatRange(0, 6e4),
              new Intl.DateTimeFormat('es-ES', { dateStyle: 'medium', timeStyle: 'full', timeZone: 'America/New_York' }).formatRange(0, 864e5),
              new Intl.DateTimeFormat('fa-IR', { weekday: 'short', year: '2-digit', month: 'short', day: 'numeric', timeZone: 'UTC' }).format(0)].join('|')",
            "19時00分00秒 米国東部標準時～19時01分00秒 米国東部標準時|31 dic 1969, 19:00:00 (hora estándar oriental)\u{2009}–\u{2009}1 ene 1970, 19:00:00 (hora estándar oriental)|پنجشنبه ۱۱ دی ۴۸",
        ),
        (
            "new Intl.DateTimeFormat('th-TH', { timeZone: 'UTC' }).formatRange(Date.UTC(2027, 0, 14), Date.UTC(2027, 2, 25))",
            "14/1/2570 – 25/3/2570",
        ),
        (
            "[new Intl.DateTimeFormat('en', { timeZone: 'asia/kolkata' }).resolvedOptions().timeZone, Intl.supportedValuesOf('currency').length,
              Intl.supportedValuesOf('collation').join(), Intl.supportedValuesOf('unit').length].join('|')",
            "Asia/Kolkata|162|compat,dict,emoji,eor,phonebk,phonetic,pinyin,searchjl,stroke,trad,unihan,zhuyin|45",
        ),
    ]);
}
