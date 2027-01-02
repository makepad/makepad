//! A size census of a code pool, as markdown on stdout ([`relax_pool_wire::census`]):
//!
//! ```text
//! pool_census [--detail APP[,APP..]] [--top N] [--tsv FILE] ARCHIVE|POOL_DIR
//! ```
//!
//! An `MKPJCP02` archive streams through once. A v3 archive ([`relax_pool_wire::v3`]) has a report
//! of its own, where `--top` names that many symbols with several bodies. A pool directory (`selector.bin`,
//! `indices/<id>.idx`, `packs/<id>.pack`) is read at its selected generation. `--detail` limits
//! the per-app template, size and record tables to apps whose label holds one of the names;
//! `--tsv` also writes one row per selected body.

use relax_pool_wire::census::{self, read_archive, render, tier_label, Census, Detail, Input, Pool, SoftSha};
use relax_pool_wire::{v3, FileId16, GenTuple, SelectorV2, WireError};
use std::io::{BufReader, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "pool_census [--detail APP[,APP..]] [--top N] [--tsv FILE] ARCHIVE|POOL_DIR";

struct Stream(BufReader<std::fs::File>);

impl Input for Stream {
    fn read_exact(&mut self, out: &mut [u8]) -> Result<(), WireError> {
        self.0.read_exact(out).map_err(|_| WireError::Truncated { at: 0, need: out.len() })
    }
}

fn hex(id: &FileId16) -> String {
    id.0.iter().map(|b| format!("{b:02x}")).collect()
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn wire(what: &Path) -> impl Fn(WireError) -> String + '_ {
    move |e| format!("{}: {e}", what.display())
}

/// A pool directory at its selected generation: the root, every pack, then every page.
fn read_dir(root: &Path, census: &mut Census) -> Result<(), String> {
    let selector = root.join("selector.bin");
    let tuple: GenTuple = SelectorV2::decode(&read(&selector)?).map_err(wire(&selector))?.current;
    let index = |id: &FileId16| root.join("indices").join(format!("{}.idx", hex(id)));
    let path = index(&tuple.index_id);
    census.root(&read(&path)?, tuple).map_err(wire(&path))?;
    for id in census.pack_ids().collect::<Vec<_>>() {
        let path = root.join("packs").join(format!("{}.pack", hex(&id)));
        census.pack(id, &read(&path)?).map_err(wire(&path))?;
    }
    for id in census.page_ids().collect::<Vec<_>>() {
        let path = index(&id);
        census.page(id, &read(&path)?).map_err(wire(&path))?;
    }
    Ok(())
}

fn tsv(pool: &Pool, path: &Path) -> Result<(), String> {
    let err = |e: std::io::Error| format!("{}: {e}", path.display());
    let mut w = std::io::BufWriter::new(std::fs::File::create(path).map_err(err)?);
    writeln!(w, "app\tstartup\ttier\tcode\tunwind\trelocs\trecord\tstored\texact\tshape\tsym\tfamily\tcert\trecord_id\tname").map_err(err)?;
    for a in &pool.apps {
        for s in &a.selected {
            let f = &pool.fns[s.fn_index as usize];
            writeln!(w, "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{:032x}\t{:032x}\t{:032x}\t{:032x}\t{:032x}\t{}\t{}", a.app.label, u8::from(s.startup), tier_label(f.rank), f.code,
                f.unwind, f.relocs, f.record, f.stored, f.exact, f.shape, s.sym, s.family, s.cert, s.fn_index, pool.name(f)).map_err(err)?;
        }
    }
    w.flush().map_err(err)
}

fn run_v3(path: &Path, top: usize) -> Result<(), String> {
    let archive = v3::Archive::open(read(path)?, None, SoftSha).map_err(wire(path))?;
    let census = census::v3::census(&archive).map_err(wire(path))?;
    std::io::stdout().write_all(census::v3::render(&census, top).as_bytes()).map_err(|e| e.to_string())
}

fn run(args: &[String]) -> Result<(), String> {
    let mut detail = Detail::default();
    let (mut input, mut tsv_out) = (None, None);
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = || it.next().ok_or(format!("{a} needs a value"));
        match a.as_str() {
            "--detail" => detail.apps = value()?.split(',').filter(|s| !s.is_empty()).map(Into::into).collect(),
            "--top" => detail.top = value()?.parse().map_err(|_| "--top needs a number".to_string())?,
            "--tsv" => tsv_out = Some(PathBuf::from(value()?)),
            _ if a.starts_with("--") || input.is_some() => return Err(format!("unexpected argument {a:?}")),
            _ => input = Some(PathBuf::from(a)),
        }
    }
    let input = input.ok_or("missing ARCHIVE or POOL_DIR")?;
    let mut census = Census::new();
    if input.is_dir() {
        read_dir(&input, &mut census)?;
    } else {
        let mut file = std::fs::File::open(&input).map_err(|e| format!("{}: {e}", input.display()))?;
        let mut magic = [0; 8];
        if file.read_exact(&mut magic).is_ok() && magic == v3::MAGIC { return run_v3(&input, detail.top); }
        file.rewind().map_err(|e| e.to_string())?;
        read_archive(&mut Stream(BufReader::with_capacity(64 << 10, file)), &mut census).map_err(wire(&input))?;
    }
    let pool = census.finish().map_err(wire(&input))?;
    if let Some(path) = &tsv_out {
        tsv(&pool, path)?;
    }
    std::io::stdout().write_all(render(&pool, &detail).as_bytes()).map_err(|e| e.to_string())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help") || args.is_empty() {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("pool_census: {e}\n{USAGE}");
            ExitCode::FAILURE
        }
    }
}
