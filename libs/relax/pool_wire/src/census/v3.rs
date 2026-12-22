//! A size census of a v3 archive ([`crate::v3`]): where its bytes go, what its bodies are, what
//! apps share and which symbols have more than one body.

use crate::frame::Sha256;
use crate::v3::{Archive, Cursor, FnPlace, Section, Tier};
use crate::WireError;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

/// The bodies of one tier, each counted once however many functions share it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TierSum {
    pub bodies: u64,
    pub code: u64,
    pub unwind: u64,
    /// Relocations, encoded.
    pub relocs: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppSum {
    pub label: String,
    pub slots: u64,
    pub startup: u64,
    /// Slots no other app has.
    pub own_slots: u64,
    /// The code its slots run, a shared body once.
    pub code: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Census {
    pub file_len: u64,
    /// Stored and decoded bytes, in file order.
    pub sections: Vec<(Section, u64, u64)>,
    pub functions: u64,
    pub absent: u64,
    pub aliases: u64,
    /// Functions whose body another function also has.
    pub sharing: u64,
    /// By [`Tier`] number.
    pub tiers: [TierSum; Tier::ALL.len()],
    /// Symbols with more than one body, and how many.
    pub variants: Vec<(String, u32)>,
    pub edges: u64,
    /// Functions with a line table, its rows and its inlined calls.
    pub lined: u64,
    pub line_rows: u64,
    pub inline_sites: u64,
    pub apps: Vec<AppSum>,
}

/// Walks every function and app of `archive`.
pub fn census<B: AsRef<[u8]>, S: Sha256>(archive: &Archive<B, S>) -> Result<Census, WireError> {
    let header = archive.header();
    let mut out = Census { file_len: header.file_len()?, ..Census::default() };
    for section in Section::ALL { out.sections.push((section, header.row(section).len, archive.decoded_len(section)?)); }
    // Bodies by place: how many functions run each and its code length.
    let mut bodies: BTreeMap<u64, u64> = BTreeMap::new();
    let mut places: Vec<Option<(u64, u64)>> = Vec::new();
    let (mut names, mut edges, mut lines) = (Cursor::default(), Cursor::default(), Cursor::default());
    let (mut last, mut run) = (None, 0);
    archive.functions(|i, row, cur| {
        out.functions += 1;
        out.edges += archive.edges(row, &mut edges)?.len() as u64;
        let table = archive.lines(row, &mut lines)?;
        out.lined += u64::from(!table.is_empty());
        out.line_rows += table.rows.len() as u64;
        out.inline_sites += table.sites.len() as u64;
        let key = archive.fn_key(i)?;
        run = if last == Some(key) { run + 1 } else { 1 };
        last = Some(key);
        if run == 2 { out.variants.push((archive.string(row.name, &mut names)?.into(), 1)); }
        if let (2.., Some(v)) = (run, out.variants.last_mut()) { v.1 = run; }
        places.push(match row.place {
            FnPlace::Absent => { out.absent += 1; None }
            FnPlace::Alias(_) => { out.aliases += 1; None }
            FnPlace::Code { verdict, offset, record_len, code_len, unwind_len, .. } => {
                let users = bodies.entry(offset).or_default();
                *users += 1;
                if *users == 1 {
                    let part = archive.body(&row.place, cur)?.part.map_or(0, |p| p.1.len() as u64);
                    let (code, unwind) = (u64::from(code_len), u64::from(unwind_len) + part);
                    let t = &mut out.tiers[verdict.tier as usize];
                    t.bodies += 1;
                    t.code += code;
                    t.unwind += unwind;
                    t.relocs += u64::from(record_len) - crate::v3::RECORD_HEAD - code - unwind;
                }
                Some((offset, code_len.into()))
            }
        });
        Ok(())
    })?;
    out.sharing = places.iter().flatten().filter(|p| bodies[&p.0] > 1).count() as u64;
    let mut users = alloc::vec![0u32; places.len()];
    let mut apps = Vec::new();
    for i in 0..archive.app_count() {
        let app = archive.app(i, &mut names)?;
        for &slot in &app.slots { users[slot as usize] += 1; }
        apps.push(app);
    }
    for app in apps {
        let code: BTreeSet<(u64, u64)> = app.slots.iter().filter_map(|&s| places[s as usize]).collect();
        out.apps.push(AppSum { label: archive.string(app.label, &mut names)?.into(), slots: app.slots.len() as u64, startup: app.startup.len() as u64,
            own_slots: app.slots.iter().filter(|&&s| users[s as usize] == 1).count() as u64, code: code.iter().map(|c| c.1).sum() });
    }
    Ok(out)
}

/// The census as markdown; `top` variants are named.
pub fn render(c: &Census, top: usize) -> String {
    let mut s = String::new();
    // Writing to a String does not fail.
    let _ = write_report(&mut s, c, top);
    s
}

fn write_report(s: &mut String, c: &Census, top: usize) -> core::fmt::Result {
    let bodies: u64 = c.tiers.iter().map(|t| t.bodies).sum();
    writeln!(s, "# Pool archive v3: {} bytes\n", c.file_len)?;
    writeln!(s, "| Section | Stored | Decoded | Of the file |\n|---|---:|---:|---:|")?;
    for (section, stored, raw) in &c.sections {
        writeln!(s, "| {} | {stored} | {raw} | {:.1}% |", section.name(), *stored as f64 * 100.0 / c.file_len.max(1) as f64)?;
    }
    writeln!(s, "\n{} functions: {bodies} bodies, {} functions share one, {} aliases, {} not built, {} edges.", c.functions, c.sharing, c.aliases, c.absent, c.edges)?;
    writeln!(s, "Lines: {} functions, {} rows, {} inlined calls.\n", c.lined, c.line_rows, c.inline_sites)?;
    writeln!(s, "| Tier | Bodies | Code | Unwind | Relocations |\n|---|---:|---:|---:|---:|")?;
    for (tier, t) in Tier::ALL.iter().zip(&c.tiers).filter(|(_, t)| t.bodies > 0) {
        writeln!(s, "| {} | {} | {} | {} | {} |", tier.label(), t.bodies, t.code, t.unwind, t.relocs)?;
    }
    writeln!(s, "\n| App | Slots | Startup | Only here | Code |\n|---|---:|---:|---:|---:|")?;
    for a in &c.apps { writeln!(s, "| {} | {} | {} | {} | {} |", a.label, a.slots, a.startup, a.own_slots, a.code)?; }
    writeln!(s, "\n{} symbols have more than one body.", c.variants.len())?;
    let mut variants: Vec<_> = c.variants.iter().collect();
    variants.sort_by_key(|v| core::cmp::Reverse(v.1));
    for (name, n) in variants.into_iter().take(top) { writeln!(s, "- {n} x `{name}`")?; }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::census::SoftSha;
    use crate::v3::{Body, GREEDY};

    #[test]
    fn a_census_accounts_for_every_byte_and_body() {
        let model = crate::v3::sample_archive();
        let bytes = model.encode(&SoftSha, GREEDY).unwrap();
        let archive = Archive::open(&bytes[..], None, SoftSha).unwrap();
        let c = census(&archive).unwrap();
        let stored: u64 = c.sections.iter().map(|s| s.1).sum();
        let hashes = archive.header().block_count().unwrap() * 32;
        assert_eq!(crate::v3::HEAD_LEN as u64 + stored + hashes, bytes.len() as u64);
        assert_eq!(c.functions, archive.header().count(Section::Fns).into());
        let read = archive.model().unwrap();
        let code = |f: &&crate::v3::Function| matches!(f.body, Body::Code(_));
        let bodies: u64 = c.tiers.iter().map(|t| t.bodies).sum();
        assert_eq!(read.functions.iter().filter(code).count() as u64, c.functions - c.absent - c.aliases);
        assert!(bodies < c.functions - c.absent - c.aliases && c.sharing > 0 && c.aliases > 0);
        // Heads, code, unwind and relocations are all of FRAMES.
        let frames: u64 = c.tiers.iter().map(|t| t.bodies * crate::v3::RECORD_HEAD + t.code + t.unwind + t.relocs).sum();
        assert_eq!(frames, archive.header().row(Section::Frames).count);
        let keys: Vec<_> = read.functions.iter().map(|f| f.key).collect();
        let groups: Vec<usize> = keys.chunk_by(|a, b| a == b).map(<[_]>::len).filter(|&n| n > 1).collect();
        assert_eq!(c.variants.iter().map(|v| v.1 as usize).collect::<Vec<_>>(), groups);
        assert!(!groups.is_empty());
        let report = render(&c, 5);
        for text in ["| LINES |", "| Oz |", "symbols have more than one body"] { assert!(report.contains(text), "{text}\n{report}"); }
    }
}
