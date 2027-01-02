//! The census as markdown tables. MiB and KiB are binary; percentages are of the scope's
//! functions or code bytes. A scope is one app, or all of them together.

use super::names::{bucket, category, crate_of, family, has_tag, tags, template, Category, BUCKETS};
use super::{tier_label, AppPool, FnSum, Pool};
use crate::image::ImageSection;
use crate::record::DiagKind;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

/// What the report holds besides its summary tables.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Detail {
    /// Apps (label substrings) given template, size and record tables; empty: every app.
    pub apps: Vec<String>,
    /// Rows of the largest-template table; the other top tables hold 30.
    pub top: usize,
}

impl Default for Detail {
    fn default() -> Self {
        Detail { apps: Vec::new(), top: 50 }
    }
}

/// What a name says, worked out once per distinct name.
struct NameInfo {
    category: Category,
    tags: u16,
    template: u32,
    family: u32,
    krate: u32,
}

#[derive(Default)]
struct Strings {
    list: Vec<String>,
    ids: BTreeMap<String, u32>,
}

impl Strings {
    fn id(&mut self, s: String) -> u32 {
        if let Some(&id) = self.ids.get(&s) {
            return id;
        }
        let id = self.list.len() as u32;
        self.list.push(s.clone());
        self.ids.insert(s, id);
        id
    }
}

/// A function an app selects.
#[derive(Clone, Copy)]
struct Item {
    f: u32,
    startup: bool,
}

struct Scope {
    label: String,
    items: Vec<Item>,
    detail: bool,
    /// Every app together.
    all: bool,
}

struct Ctx<'a> {
    pool: &'a Pool,
    info: Vec<NameInfo>,
    strings: Strings,
}

impl Ctx<'_> {
    fn f(&self, i: &Item) -> &FnSum {
        &self.pool.fns[i.f as usize]
    }
    fn info(&self, i: &Item) -> &NameInfo {
        &self.info[self.f(i).name as usize]
    }
    fn s(&self, id: u32) -> &str {
        &self.strings.list[id as usize]
    }
}

/// The whole report.
pub fn render(pool: &Pool, detail: &Detail) -> String {
    let mut strings = Strings::default();
    let info = pool.names.iter().map(|n| {
        let t = template(n);
        NameInfo { category: category(n), tags: tags(n), family: strings.id(family(&t)), template: strings.id(t), krate: strings.id(crate_of(n).into()) }
    }).collect();
    let cx = Ctx { pool, info, strings };
    let wanted = |label: &str| detail.apps.is_empty() || detail.apps.iter().any(|d| label.contains(d.as_str()));
    let mut scopes: Vec<Scope> = pool.apps.iter().map(|a| Scope {
        label: a.app.label.clone(),
        items: a.selected.iter().map(|s| Item { f: s.fn_index, startup: s.startup }).collect(),
        detail: wanted(&a.app.label),
        all: false,
    }).collect();
    if pool.apps.len() > 1 {
        let items = scopes.iter().flat_map(|s| s.items.iter().copied()).collect();
        scopes.insert(0, Scope { label: format!("all {} apps", pool.apps.len()), items, detail: true, all: true });
    }
    let mut out = String::new();
    overview(&mut out, &cx);
    apps(&mut out, &cx);
    categories(&mut out, &cx, &scopes);
    crates(&mut out, &cx, &scopes);
    for s in scopes.iter().filter(|s| s.detail && !s.all) {
        templates(&mut out, &cx, s, detail.top);
    }
    sizes(&mut out, &cx, &scopes);
    sharing(&mut out, &cx, &scopes);
    if pool.apps.len() > 1 {
        cross_app(&mut out, &cx);
    }
    records(&mut out, &cx, &scopes);
    files(&mut out, &cx);
    out
}

// ------------------------------------------------------------ formatting

fn mib(b: u64) -> String {
    format!("{:.2}", b as f64 / 1048576.0)
}

fn kib(b: u64) -> String {
    format!("{:.1}", b as f64 / 1024.0)
}

fn pct(part: u64, whole: u64) -> String {
    if whole == 0 { "-".into() } else { format!("{:.1}%", part as f64 * 100.0 / whole as f64) }
}

fn ratio(a: u64, b: u64) -> String {
    if b == 0 { "-".into() } else { format!("{:.2}x", a as f64 / b as f64) }
}

fn n(v: u64) -> String {
    let digits = format!("{v}");
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn code(s: &str) -> String {
    format!("`{}`", s.replace('|', "\\|").replace('`', "'"))
}

/// A markdown table; columns whose cells are all numbers align right.
fn table(out: &mut String, head: &[&str], rows: &[Vec<String>]) {
    let numeric = |c: usize| rows.iter().filter_map(|r| r.get(c)).all(|v| v.is_empty() || v.starts_with(|ch: char| ch.is_ascii_digit() || ch == '-'));
    let _ = writeln!(out, "| {} |", head.join(" | "));
    let _ = writeln!(out, "|{}", (0..head.len()).map(|c| if c > 0 && numeric(c) { "---:|" } else { "---|" }).collect::<String>());
    for r in rows {
        let _ = writeln!(out, "| {} |", r.join(" | "));
    }
    out.push('\n');
}

#[derive(Clone, Copy, Default)]
struct Sum {
    fns: u64,
    code: u64,
}

impl Sum {
    fn add(&mut self, code: u32) {
        self.fns += 1;
        self.code += u64::from(code);
    }
}

fn totals(cx: &Ctx<'_>, items: &[Item]) -> (Sum, Sum, Sum) {
    let (mut all, mut startup, mut cold) = (Sum::default(), Sum::default(), Sum::default());
    for i in items {
        let c = cx.f(i).code;
        all.add(c);
        if i.startup { startup.add(c) } else { cold.add(c) }
    }
    (all, startup, cold)
}

// ------------------------------------------------------------ sections

fn overview(out: &mut String, cx: &Ctx<'_>) {
    let p = cx.pool;
    let (mut startup, mut cold) = ((0u64, 0u64), (0u64, 0u64));
    for s in p.packs.values() {
        let t = if s.startup { &mut startup } else { &mut cold };
        t.0 += 1;
        t.1 += s.file_len;
    }
    let pages: u64 = p.apps.iter().map(|a| a.app.page_len).sum();
    let total = p.root_len + startup.1 + cold.1 + pages + p.meta;
    let slots: u64 = p.apps.iter().map(|a| a.selected.len() as u64).sum();
    let _ = writeln!(out, "# Pool census\n");
    let _ = writeln!(out, "{} {}, {} physical slots, {} distinct function records, {} distinct names.\n", p.apps.len(),
        if p.apps.len() == 1 { "app" } else { "apps" }, n(slots),
        n(p.fns.len() as u64), n(p.names.len() as u64));
    let rows = [
        ("root catalog", 1, p.root_len),
        ("startup packs (pack 0)", startup.0, startup.1),
        ("cold packs", cold.0, cold.1),
        ("image pages", p.apps.len() as u64, pages),
        ("release meta", u64::from(p.meta > 0), p.meta),
    ];
    let mut t: Vec<Vec<String>> = rows.iter().map(|&(k, files, b)| alloc::vec![k.into(), n(files), mib(b), pct(b, total)]).collect();
    t.push(alloc::vec!["**total**".into(), String::new(), mib(total), "100%".into()]);
    table(out, &["pool files", "files", "MiB", "%"], &t);
}

fn apps(out: &mut String, cx: &Ctx<'_>) {
    let p = cx.pool;
    let _ = writeln!(out, "## Apps\n");
    let _ = writeln!(out, "Startup: the slots a sealed image's startup pack (pack 0) also carries. Code is raw machine code of the selected \
        bodies. Total is the app's startup pack, cold packs and image page; x code divides it by the code.\n");
    let mut rows = Vec::new();
    let mut tiers = Vec::new();
    let mut slots = Vec::new();
    let mut sum = [0u64; 10];
    let mut tier_sum = [(0u64, 0u64); 6];
    for a in &p.apps {
        let items: Vec<Item> = a.selected.iter().map(|s| Item { f: s.fn_index, startup: s.startup }).collect();
        let (all, st, cold) = totals(cx, &items);
        let (mut sp, mut cp) = (0u64, 0u64);
        for id in &a.app.packs {
            let s = p.packs.get(id).copied().unwrap_or_default();
            if s.startup { sp += s.file_len } else { cp += s.file_len }
        }
        let total = sp + cp + a.app.page_len;
        let row = [all.fns, st.fns, st.code, cold.fns, cold.code, all.code, sp, cp, a.app.page_len, total];
        for (s, v) in sum.iter_mut().zip(row) { *s += v; }
        rows.push(alloc::vec![code(&a.app.label), n(all.fns), n(st.fns), mib(st.code), n(cold.fns), mib(cold.code), mib(all.code),
            mib(sp), mib(cp), mib(a.app.page_len), mib(total), ratio(total, all.code)]);
        let mut t = [(0u64, 0u64); 6];
        for i in &items {
            let f = cx.f(i);
            let e = &mut t[usize::from(f.rank.min(5))];
            e.0 += 1;
            e.1 += u64::from(f.code);
        }
        for (s, v) in tier_sum.iter_mut().zip(t) { s.0 += v.0; s.1 += v.1; }
        let mut row = alloc::vec![code(&a.app.label)];
        row.extend(t.iter().map(|&(c, b)| format!("{} / {}", n(c), mib(b))));
        tiers.push(row);
        slots.push(alloc::vec![code(&a.app.label), n(a.app.total_syms.into()), n(a.selected.len() as u64), n(a.app.shared.into()), n(a.app.aliases.into()),
            n(a.app.unselected.into()), n(a.app.data_items), mib(a.app.data_bytes), mib(a.app.startup_raw), mib(a.app.startup_code),
            mib(a.app.startup_unwind)]);
    }
    if p.apps.len() > 1 {
        rows.push(alloc::vec![format!("**sum of {} apps**", p.apps.len()), n(sum[0]), n(sum[1]), mib(sum[2]), n(sum[3]), mib(sum[4]),
            mib(sum[5]), mib(sum[6]), mib(sum[7]), mib(sum[8]), mib(sum[9]), ratio(sum[9], sum[5])]);
        let mut row = alloc::vec![format!("**sum of {} apps**", p.apps.len())];
        row.extend(tier_sum.iter().map(|&(c, b)| format!("{} / {}", n(c), mib(b))));
        tiers.push(row);
    }
    table(out, &["app", "fns", "startup fns", "startup code MiB", "cold fns", "cold code MiB", "code MiB", "startup pack MiB",
        "cold packs MiB", "image MiB", "total MiB", "x code"], &rows);
    let _ = writeln!(out, "Tiers (fns / code MiB):\n");
    let head = ["app", tier_label(0), tier_label(1), tier_label(2), tier_label(3), tier_label(4), tier_label(5)];
    table(out, &head, &tiers);
    let _ = writeln!(out, "Image slots: physical slots select a body, shared ones a record stored for another function; aliases forward; unselected compile on demand. Startup rows: what \
        the startup pack's compact bodies hold.\n");
    table(out, &["app", "image syms", "physical", "shared", "aliases", "unselected", "baked data items", "baked data MiB", "startup rows MiB",
        "startup code MiB", "startup unwind MiB"], &slots);
}

fn categories(out: &mut String, cx: &Ctx<'_>, scopes: &[Scope]) {
    let _ = writeln!(out, "## Rust idioms and exception paths\n");
    let _ = writeln!(out, "Each body is in the first category whose rules its name matches, in table order (exclusive); tagged counts \
        every body a category's rules match (overlapping). The last two rows are by crate.\n");
    for s in scopes.iter().filter(|s| s.detail) {
        let (all, _, _) = totals(cx, &s.items);
        let mut excl = [(Sum::default(), Sum::default()); Category::ALL.len()];
        let mut tagged = [Sum::default(); Category::ALL.len()];
        for i in &s.items {
            let (f, info) = (cx.f(i), cx.info(i));
            let e = &mut excl[info.category as usize];
            e.0.add(f.code);
            if i.startup { e.1.add(f.code) }
            for c in Category::IDIOMS {
                if has_tag(info.tags, c) { tagged[c as usize].add(f.code) }
            }
        }
        let rows: Vec<Vec<String>> = Category::ALL.iter().map(|&c| {
            let (e, st) = excl[c as usize];
            let t = tagged[c as usize];
            let tag = if Category::IDIOMS.contains(&c) {
                [n(t.fns), pct(t.fns, all.fns), mib(t.code), pct(t.code, all.code)]
            } else {
                ["".into(), "".into(), "".into(), "".into()]
            };
            let mut r = alloc::vec![c.label().into(), n(e.fns), pct(e.fns, all.fns), mib(e.code), pct(e.code, all.code),
                format!("{}", e.code.checked_div(e.fns).unwrap_or(0)), n(st.fns), kib(st.code)];
            r.extend(tag);
            r
        }).collect();
        let _ = writeln!(out, "### {}\n", code(&s.label));
        table(out, &["category", "fns", "% fns", "code MiB", "% code", "avg B", "startup fns", "startup KiB", "tagged fns", "tagged % fns",
            "tagged MiB", "tagged % code"], &rows);
    }
    let apps: Vec<&Scope> = scopes.iter().filter(|s| !s.all).collect();
    if apps.len() > 1 {
        let _ = writeln!(out, "### % of each app's code by category\n");
        let mut head = alloc::vec!["category"];
        head.extend(apps.iter().map(|s| s.label.as_str()));
        let mut rows = Vec::new();
        for c in Category::ALL {
            let mut r = alloc::vec![String::from(c.label())];
            for s in &apps {
                let (all, _, _) = totals(cx, &s.items);
                let part: u64 = s.items.iter().filter(|i| cx.info(i).category == c).map(|i| u64::from(cx.f(i).code)).sum();
                r.push(pct(part, all.code));
            }
            rows.push(r);
        }
        table(out, &head, &rows);
    }
}

fn crates(out: &mut String, cx: &Ctx<'_>, scopes: &[Scope]) {
    let _ = writeln!(out, "## Crates\n");
    let _ = writeln!(out, "By the crate a name starts with (a shim's callee's crate; drop and other glue apart).\n");
    for s in scopes.iter().filter(|s| s.detail) {
        let (all, _, _) = totals(cx, &s.items);
        let mut by: BTreeMap<u32, (Sum, u64)> = BTreeMap::new();
        for i in &s.items {
            let e = by.entry(cx.info(i).krate).or_default();
            e.0.add(cx.f(i).code);
            e.1 += u64::from(i.startup);
        }
        let mut v: Vec<(u32, (Sum, u64))> = by.into_iter().collect();
        v.sort_by_key(|e| core::cmp::Reverse(e.1 .0.code));
        let shown = 40.min(v.len());
        let mut rows: Vec<Vec<String>> = v[..shown].iter().map(|(k, (sum, st))| {
            alloc::vec![code(cx.s(*k)), n(sum.fns), pct(sum.fns, all.fns), mib(sum.code), pct(sum.code, all.code), n(*st)]
        }).collect();
        if v.len() > shown {
            let rest = v[shown..].iter().fold((Sum::default(), 0u64), |a, (_, (s, st))| (Sum { fns: a.0.fns + s.fns, code: a.0.code + s.code }, a.1 + st));
            rows.push(alloc::vec![format!("{} other crates", v.len() - shown), n(rest.0.fns), pct(rest.0.fns, all.fns), mib(rest.0.code),
                pct(rest.0.code, all.code), n(rest.1)]);
        }
        let _ = writeln!(out, "### {}\n", code(&s.label));
        table(out, &["crate", "fns", "% fns", "code MiB", "% code", "startup fns"], &rows);
    }
}

fn templates(out: &mut String, cx: &Ctx<'_>, s: &Scope, top: usize) {
    let (all, _, _) = totals(cx, &s.items);
    let _ = writeln!(out, "## Templates: {}\n", code(&s.label));
    let _ = writeln!(out, "Relax names carry no generic arguments, so a template is a name with glue and shim arguments removed; \
        instances are its monomorphized bodies.\n");
    let mut by: BTreeMap<u32, (Sum, u64)> = BTreeMap::new();
    let mut fam: BTreeMap<u32, (Sum, BTreeSet<u32>)> = BTreeMap::new();
    for i in &s.items {
        let info = cx.info(i);
        let e = by.entry(info.template).or_default();
        e.0.add(cx.f(i).code);
        e.1 += u64::from(i.startup);
        if info.family != info.template {
            let e = fam.entry(info.family).or_default();
            e.0.add(cx.f(i).code);
            e.1.insert(info.template);
        }
    }
    let mut v: Vec<(u32, (Sum, u64))> = by.into_iter().collect();
    v.sort_by(|a, b| b.1 .0.code.cmp(&a.1 .0.code).then(a.0.cmp(&b.0)));
    let rows: Vec<Vec<String>> = v.iter().take(top).enumerate().map(|(r, (t, (sum, st)))| {
        alloc::vec![format!("{}", r + 1), code(cx.s(*t)), n(sum.fns), kib(sum.code), format!("{}", sum.code / sum.fns.max(1)),
            pct(sum.code, all.code), n(*st)]
    }).collect();
    let _ = writeln!(out, "### Largest templates by code ({} templates)\n", n(v.len() as u64));
    table(out, &["#", "template", "instances", "code KiB", "avg B", "% code", "startup"], &rows);
    let mut v2 = v.clone();
    v2.sort_by(|a, b| b.1 .0.fns.cmp(&a.1 .0.fns).then(a.0.cmp(&b.0)));
    let rows: Vec<Vec<String>> = v2.iter().take(30).enumerate().map(|(r, (t, (sum, _)))| {
        alloc::vec![format!("{}", r + 1), code(cx.s(*t)), n(sum.fns), kib(sum.code), format!("{}", sum.code / sum.fns.max(1)),
            pct(sum.code, all.code)]
    }).collect();
    let _ = writeln!(out, "### Most instantiated templates\n");
    table(out, &["#", "template", "instances", "code KiB", "avg B", "% code"], &rows);
    // Records whose payload an earlier record of the scope already has, by template.
    let mut dups: BTreeMap<u32, [Sum; 2]> = BTreeMap::new();
    let (mut exact, mut shape) = (BTreeSet::new(), BTreeSet::new());
    for i in &distinct(&s.items) {
        let f = cx.f(i);
        let e = dups.entry(cx.info(i).template).or_default();
        if !exact.insert(f.exact) { e[0].add(f.code) }
        if !shape.insert(f.shape) { e[1].add(f.code) }
    }
    let saved: u64 = dups.values().map(|d| d[0].code).sum();
    let instances: BTreeMap<u32, u64> = v.iter().map(|(t, (sum, _))| (*t, sum.fns)).collect();
    let mut v3: Vec<(u32, [Sum; 2])> = dups.into_iter().filter(|(_, d)| d[1].fns > 0).collect();
    v3.sort_by(|a, b| b.1[0].code.cmp(&a.1[0].code).then(b.1[1].code.cmp(&a.1[1].code)).then(a.0.cmp(&b.0)));
    let rows: Vec<Vec<String>> = v3.iter().take(30).enumerate().map(|(r, (t, [e, sh]))| {
        alloc::vec![format!("{}", r + 1), code(cx.s(*t)), n(instances.get(t).copied().unwrap_or(0)), n(e.fns), kib(e.code), pct(e.code, saved),
            n(sh.fns), kib(sh.code)]
    }).collect();
    let _ = writeln!(out, "### Templates with the most identical bodies\n");
    let _ = writeln!(out, "Records an earlier record of the scope matches (exact or shape, as under Identical bodies), by template; \
        % is of all exact savings.\n");
    table(out, &["#", "template", "instances", "exact dups", "exact saved KiB", "% saved", "shape dups", "shape saved KiB"], &rows);
    let mut big: Vec<&Item> = s.items.iter().collect();
    big.sort_by(|a, b| cx.f(b).code.cmp(&cx.f(a).code).then(a.f.cmp(&b.f)));
    let rows: Vec<Vec<String>> = big.iter().take(30).enumerate().map(|(r, i)| {
        let f = cx.f(i);
        alloc::vec![format!("{}", r + 1), code(cx.pool.name(f)), kib(f.code.into()), tier_label(f.rank).into(),
            if i.startup { "yes".into() } else { String::new() }, n(f.unwind.into()), n(f.relocs.into())]
    }).collect();
    let _ = writeln!(out, "### Largest functions\n");
    table(out, &["#", "function", "code KiB", "tier", "startup", "unwind B", "relocs"], &rows);
    let mut f: Vec<(u32, (Sum, BTreeSet<u32>))> = fam.into_iter().collect();
    f.sort_by(|a, b| b.1 .0.code.cmp(&a.1 .0.code).then(a.0.cmp(&b.0)));
    let rows: Vec<Vec<String>> = f.iter().take(20).enumerate().map(|(r, (t, (sum, closures)))| {
        alloc::vec![format!("{}", r + 1), code(cx.s(*t)), n(closures.len() as u64), n(sum.fns), kib(sum.code), pct(sum.code, all.code)]
    }).collect();
    let _ = writeln!(out, "### Closure families (`#N` removed)\n");
    table(out, &["#", "family", "closures", "instances", "code KiB", "% code"], &rows);
}

fn sizes(out: &mut String, cx: &Ctx<'_>, scopes: &[Scope]) {
    let _ = writeln!(out, "## Body sizes\n");
    let _ = writeln!(out, "Raw machine code per body, by bucket; startup and cold percentages are of their own totals.\n");
    for s in scopes.iter().filter(|s| s.detail) {
        let (all, st, cold) = totals(cx, &s.items);
        let mut b = [[Sum::default(); 3]; BUCKETS.len()];
        for i in &s.items {
            let c = cx.f(i).code;
            let row = &mut b[bucket(c)];
            row[0].add(c);
            row[if i.startup { 1 } else { 2 }].add(c);
        }
        let rows: Vec<Vec<String>> = BUCKETS.iter().zip(b).map(|(&(_, label), [a, s1, c])| {
            alloc::vec![label.into(), n(a.fns), pct(a.fns, all.fns), kib(a.code), pct(a.code, all.code), n(s1.fns), pct(s1.fns, st.fns),
                kib(s1.code), pct(s1.code, st.code), n(c.fns), pct(c.fns, cold.fns), kib(c.code), pct(c.code, cold.code)]
        }).collect();
        let _ = writeln!(out, "### {}\n", code(&s.label));
        table(out, &["code size", "fns", "% fns", "code KiB", "% code", "startup fns", "% startup", "startup KiB", "% startup code",
            "cold fns", "% cold", "cold KiB", "% cold code"], &rows);
        // What the scope's distinct cold records of each size cost: (records, code, record bytes, stored bytes).
        let recs = distinct(&s.items);
        let mut c = [[0u64; 4]; BUCKETS.len()];
        for i in &recs {
            let f = cx.f(i);
            let row = &mut c[bucket(f.code)];
            for (a, b) in row.iter_mut().zip([1, f.code.into(), f.record.into(), f.stored]) { *a += b; }
        }
        let stored: u64 = c.iter().map(|r| r[3]).sum();
        let rows: Vec<Vec<String>> = BUCKETS.iter().zip(c).map(|(&(_, label), [k, code_b, rec, st])| {
            alloc::vec![label.into(), n(k), mib(code_b), mib(rec), mib(st), n(rec / k.max(1)), n(st / k.max(1)), ratio(rec, code_b), pct(st, stored)]
        }).collect();
        let _ = writeln!(out, "Cold records by body size: what each costs beside its code.\n");
        table(out, &["code size", "records", "code MiB", "record MiB", "stored MiB", "record B each", "stored B each", "record / code",
            "% of stored"], &rows);
    }
}

/// Distinct records of a scope, in first-seen order.
fn distinct(items: &[Item]) -> Vec<Item> {
    let mut seen = BTreeSet::new();
    items.iter().copied().filter(|i| seen.insert(i.f)).collect()
}

fn sharing(out: &mut String, cx: &Ctx<'_>, scopes: &[Scope]) {
    let _ = writeln!(out, "## Identical bodies (ICF ceiling)\n");
    let _ = writeln!(out, "Within each scope: distinct records, then records whose payload another record of the scope already has. \
        Exact: code, unwind, part, relocations and symbols equal (pass-1 safe ICF). Shape: the same with callee symbols renumbered by \
        first use (the bound of iterated safe ICF and shape-polymorphic lowering). Stored is the duplicates' share of compressed pack bytes.\n");
    let mut rows = Vec::new();
    for s in scopes {
        let recs = distinct(&s.items);
        let (all, _, _) = totals(cx, &recs);
        let stored: u64 = recs.iter().map(|i| cx.f(i).stored).sum();
        let mut r = alloc::vec![code(&s.label), n(s.items.len() as u64), n(recs.len() as u64), mib(all.code), mib(stored)];
        for key in [|f: &FnSum| f.exact, |f: &FnSum| f.shape] {
            let mut seen = BTreeSet::new();
            let (mut dup, mut code_saved, mut stored_saved) = (0u64, 0u64, 0u64);
            for i in &recs {
                let f = cx.f(i);
                if !seen.insert(key(f)) {
                    dup += 1;
                    code_saved += u64::from(f.code);
                    stored_saved += f.stored;
                }
            }
            r.extend([n(seen.len() as u64), n(dup), mib(code_saved), pct(code_saved, all.code), mib(stored_saved), pct(stored_saved, stored)]);
        }
        rows.push(r);
    }
    table(out, &["scope", "slots", "records", "code MiB", "stored MiB", "exact unique", "exact dups", "exact code saved MiB", "%",
        "exact stored saved MiB", "%", "shape unique", "shape dups", "shape code saved MiB", "%", "shape stored saved MiB", "%"], &rows);
}

fn cross_app(out: &mut String, cx: &Ctx<'_>) {
    let apps = &cx.pool.apps;
    let _ = writeln!(out, "## Across apps\n");
    let _ = writeln!(out, "How many apps hold a function (by slot symbol) or an identical body (by exact payload). Duplicate bytes are the \
        copies beyond the first: what one shared copy would remove.\n");
    // key -> (apps bitset, instances, code of all, code of first, stored of all, stored of first, exact payloads)
    struct Acc {
        apps: u64,
        n: u64,
        code: u64,
        first_code: u64,
        stored: u64,
        first_stored: u64,
        payloads: BTreeSet<u128>,
    }
    let mut by_sym: BTreeMap<u128, Acc> = BTreeMap::new();
    let mut by_exact: BTreeMap<u128, Acc> = BTreeMap::new();
    for (ai, a) in apps.iter().enumerate() {
        let bit = 1u64 << ai.min(63);
        for s in &a.selected {
            let f = &cx.pool.fns[s.fn_index as usize];
            for (map, key) in [(&mut by_sym, s.sym), (&mut by_exact, f.exact)] {
                let e = map.entry(key).or_insert(Acc { apps: 0, n: 0, code: 0, first_code: u64::from(f.code), stored: 0,
                    first_stored: f.stored, payloads: BTreeSet::new() });
                e.apps |= bit;
                e.n += 1;
                e.code += u64::from(f.code);
                e.stored += f.stored;
                e.payloads.insert(f.exact);
            }
        }
    }
    for (title, map, extra) in [("By function (slot symbol)", &by_sym, true), ("By identical body (exact payload)", &by_exact, false)] {
        let mut rows = Vec::new();
        let mut total = [0u64; 7];
        for k in 1..=apps.len() as u32 {
            let mut t = [0u64; 7];
            for e in map.values().filter(|e| e.apps.count_ones() == k) {
                t[0] += 1;
                t[1] += e.n;
                t[2] += e.code;
                t[3] += e.code - e.first_code;
                t[4] += e.stored - e.first_stored;
                t[5] += u64::from(e.payloads.len() == 1);
            }
            for (a, b) in total.iter_mut().zip(t) { *a += b; }
            let mut r = alloc::vec![format!("{k}"), n(t[0]), n(t[1]), mib(t[2]), mib(t[3]), mib(t[4])];
            if extra { r.push(n(t[5])); }
            rows.push(r);
        }
        let mut r = alloc::vec!["**all**".into(), n(total[0]), n(total[1]), mib(total[2]), mib(total[3]), mib(total[4])];
        if extra { r.push(n(total[5])); }
        rows.push(r);
        let _ = writeln!(out, "### {title}\n");
        let mut head = alloc::vec!["apps", "keys", "instances", "code MiB", "duplicate code MiB", "duplicate stored MiB"];
        if extra { head.push("one body everywhere"); }
        table(out, &head, &rows);
    }
    twins(out, cx);
}

/// One function (slot symbol) with one payload in several apps: what its records differ in.
fn twins(out: &mut String, cx: &Ctx<'_>) {
    const PARTS: [&str; 6] = ["one shared record", "code key", "certificate", "tier + feature stamp", "name", "diagnostics"];
    struct Twin {
        apps: u32,
        first: u32,
        differ: u8,
        dup_stored: u64,
    }
    let fns = &cx.pool.fns;
    let mut twins: BTreeMap<(u128, u128), Twin> = BTreeMap::new();
    for a in &cx.pool.apps {
        for s in &a.selected {
            let f = &fns[s.fn_index as usize];
            let t = twins.entry((s.sym, f.exact)).or_insert(Twin { apps: 0, first: s.fn_index, differ: 0, dup_stored: 0 });
            t.apps += 1;
            if t.apps == 1 { continue; }
            let (g, k, l) = (&fns[t.first as usize], &f.keys, &fns[t.first as usize].keys);
            let differ = [s.fn_index == t.first, k.code_key != l.code_key, k.cert != l.cert, k.tier != l.tier, f.name != g.name, k.diag != l.diag];
            for (bit, d) in differ.into_iter().enumerate() {
                t.differ |= u8::from(d) << bit;
            }
            if s.fn_index != t.first { t.dup_stored += f.stored; }
        }
    }
    let mut combos: BTreeMap<u8, (u64, u64)> = BTreeMap::new();
    let mut all = 0u64;
    for t in twins.values().filter(|t| t.apps > 1) {
        let e = combos.entry(t.differ).or_default();
        e.0 += 1;
        e.1 += t.dup_stored;
        all += 1;
    }
    let mut v: Vec<(u8, (u64, u64))> = combos.into_iter().collect();
    v.sort_by(|a, b| b.1 .0.cmp(&a.1 .0).then(a.0.cmp(&b.0)));
    let rows: Vec<Vec<String>> = v.iter().map(|&(bits, (count, stored))| {
        let parts: Vec<&str> = PARTS.iter().enumerate().filter(|(i, _)| bits >> i & 1 != 0).map(|(_, p)| *p).collect();
        alloc::vec![if parts.is_empty() { "nothing".into() } else { parts.join(" + ") }, n(count), pct(count, all), mib(stored)]
    }).collect();
    let _ = writeln!(out, "### One function, one body, several apps: what its records differ in\n");
    let _ = writeln!(out, "Each function (slot symbol) with one exact payload in two or more apps, by the record parts its later copies \
        differ in from the first app's; the payload alone would let them share one record. Duplicate stored: the copies beyond the first.\n");
    table(out, &["records differ in", "functions", "%", "duplicate stored MiB"], &rows);
}

fn records(out: &mut String, cx: &Ctx<'_>, scopes: &[Scope]) {
    let _ = writeln!(out, "## What a cold function record holds\n");
    let _ = writeln!(out, "Decoded bytes of each scope's distinct cold-pack function records (stamped schema), by part; diagnostic entries \
        include their 10-byte heads. Stored is the records' share of compressed frames.\n");
    let kinds = [DiagKind::ReloadDeps, DiagKind::FnName, DiagKind::Lines, DiagKind::PcMap, DiagKind::Name, DiagKind::Note];
    let shown: Vec<&Scope> = scopes.iter().filter(|s| s.detail).collect();
    let recs: Vec<Vec<Item>> = shown.iter().map(|s| distinct(&s.items)).collect();
    let mut head = alloc::vec!["part"];
    for s in &shown {
        head.push(s.label.as_str());
        head.push("%");
    }
    let mut rows = Vec::new();
    let totals: Vec<u64> = recs.iter().map(|r| r.iter().map(|i| u64::from(cx.f(i).record)).sum()).collect();
    let mut push = |label: String, get: &dyn Fn(&FnSum) -> u64| {
        let mut r = alloc::vec![label];
        for (rs, &t) in recs.iter().zip(&totals) {
            let v: u64 = rs.iter().map(|i| get(cx.f(i))).sum();
            r.push(mib(v));
            r.push(pct(v, t));
        }
        rows.push(r);
    };
    push("code".into(), &|f: &FnSum| f.code.into());
    push("unwind (host + part)".into(), &|f: &FnSum| f.unwind.into());
    push("symbols (32 B each)".into(), &|f: &FnSum| u64::from(f.syms) * 32);
    push("relocations (18 B each)".into(), &|f: &FnSum| u64::from(f.relocs) * 18);
    push("fixed header + stamp".into(), &|f: &FnSum| f.fixed().into());
    push("all diagnostics".into(), &|f: &FnSum| f.diag.iter().map(|&d| u64::from(d)).sum());
    for k in kinds {
        push(format!("  diag {k:?}"), &move |f: &FnSum| u64::from(f.diag[k as usize - 1]));
    }
    push("**record bytes**".into(), &|f: &FnSum| u64::from(f.record));
    push("stored (compressed)".into(), &|f: &FnSum| f.stored);
    let mut counts = alloc::vec![String::from("records (count)")];
    for rs in &recs {
        counts.push(n(rs.len() as u64));
        counts.push(String::new());
    }
    rows.push(counts);
    table(out, &head, &rows);
}

fn files(out: &mut String, cx: &Ctx<'_>) {
    let p = cx.pool;
    let _ = writeln!(out, "## Pack and page bytes\n");
    let mut rows = Vec::new();
    for (label, startup) in [("startup packs", true), ("cold packs", false)] {
        let v: Vec<_> = p.packs.values().filter(|s| s.startup == startup).collect();
        let sum = |g: fn(&super::PackSum) -> u64| v.iter().map(|s| g(s)).sum::<u64>();
        let (file, stored, raw) = (sum(|s| s.file_len), sum(|s| s.stored), sum(|s| s.raw));
        rows.push(alloc::vec![label.into(), n(v.len() as u64), mib(file), mib(file - stored - sum(|s| s.lines_stored)), mib(stored), mib(raw), ratio(raw, stored),
            n(sum(|s| s.records)), n(sum(|s| s.data_records)), mib(sum(|s| s.data_bytes)), mib(sum(|s| s.data_stored))]);
    }
    table(out, &["packs", "files", "file MiB", "head + tables MiB", "frames MiB", "decoded MiB", "decoded / stored", "records",
        "data records", "data decoded MiB", "data stored MiB"], &rows);
    let sum = |g: fn(&super::PackSum) -> u64| n(p.packs.values().map(g).sum());
    let _ = writeln!(out, "Line tables of all packs, in bytes, with the frames they are apart from:\n");
    table(out, &["frames stored", "lines stored", "strings", "records' tables", "sharers' tables"], &[alloc::vec![sum(|s| s.stored),
        sum(|s| s.lines_stored), sum(|s| s.lines[0]), sum(|s| s.lines[1]), sum(|s| s.lines[2])]]);
    let _ = writeln!(out, "Startup pack against the cold copies of the same startup slots:\n");
    let mut rows = Vec::new();
    for a in &p.apps {
        let pack0: u64 = a.app.packs.iter().filter_map(|id| p.packs.get(id)).filter(|s| s.startup).map(|s| s.file_len).sum();
        let (mut rec, mut stored, mut n_st) = (0u64, 0u64, 0u64);
        for s in a.selected.iter().filter(|s| s.startup) {
            let f = &p.fns[s.fn_index as usize];
            rec += u64::from(f.record);
            stored += f.stored;
            n_st += 1;
        }
        rows.push(alloc::vec![code(&a.app.label), n(n_st), mib(pack0), mib(a.app.startup_raw), mib(rec), mib(stored)]);
    }
    table(out, &["app", "startup slots", "startup pack MiB", "startup bodies MiB", "cold copies: records MiB", "cold copies: stored MiB"], &rows);
    let _ = writeln!(out, "Image page sections (stored MiB):\n");
    let mut head = alloc::vec!["section"];
    if p.apps.len() > 1 { head.push("all apps"); }
    head.extend(p.apps.iter().map(|a| a.app.label.as_str()));
    head.push("% of pages");
    let pages: u64 = p.apps.iter().map(|a| a.app.page_len).sum();
    let mut rows = Vec::new();
    let at = |a: &AppPool, s: ImageSection| a.app.sections.iter().find(|(x, _)| *x == s).map_or(0, |&(_, b)| b);
    for s in ImageSection::ORDER {
        let all: u64 = p.apps.iter().map(|a| at(a, s)).sum();
        let mut r = alloc::vec![format!("{s:?}")];
        if p.apps.len() > 1 { r.push(mib(all)); }
        r.extend(p.apps.iter().map(|a| mib(at(a, s))));
        r.push(pct(all, pages));
        rows.push(r);
    }
    let heads: u64 = pages - p.apps.iter().map(|a| a.app.sections.iter().map(|&(_, b)| b).sum::<u64>()).sum::<u64>();
    let mut r = alloc::vec!["head + padding".into()];
    if p.apps.len() > 1 { r.push(mib(heads)); }
    r.extend(p.apps.iter().map(|a| mib(a.app.page_len - a.app.sections.iter().map(|&(_, b)| b).sum::<u64>())));
    r.push(pct(heads, pages));
    rows.push(r);
    table(out, &head, &rows);
}
