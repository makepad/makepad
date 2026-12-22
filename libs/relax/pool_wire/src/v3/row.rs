//! FNS: per function columns, [`FN_ROWS`] rows to a block. A block starts with where its first
//! row's edges and lines are (u64 each); the columns follow, each stored a byte plane at a time
//! (every row's lowest byte, then every row's next), which compresses and still reads one row
//! without the others. A row's own edge and line offsets are the base plus the lengths before it.

use super::*;
use super::model::{Limits, Verdict};

/// Column widths: node, name, class, tier, mode, flags, log2 align, stamp, profile generation,
/// frame size, entry, place, record length, code length, unwind length, edge length, line length.
const COLUMNS: [usize; 17] = [4, 4, 1, 1, 1, 1, 1, 2, 8, 4, 4, 8, 4, 4, 4, 4, 4];
const ROW_LEN: usize = 59;
const BASES: usize = 16;
const EDGE_LEN: usize = 15;
const LINE_LEN: usize = 16;

const ABSENT: u64 = 0;
const ALIAS: u64 = 1;
const CODE: u64 = 2;

/// Where a function's body is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FnPlace {
    /// Not built.
    Absent,
    /// The first row of the symbol whose code it runs.
    Alias(u32),
    /// What a linker reserves and checks before it reads the body from FRAMES. Functions with
    /// equal places share one body.
    Code { verdict: Verdict, stamp: u32, align: u32, frame_size: u32, entry: u32, offset: u64, record_len: u32, code_len: u32, unwind_len: u32 },
}

/// One function's columns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FnRow {
    pub node: u32,
    pub name: u32,
    pub place: FnPlace,
    pub edge_off: u64,
    pub edge_len: u32,
    pub line_off: u64,
    pub line_len: u32,
}

/// The decoded length of a block of `rows` rows.
pub(super) const fn block_len(rows: usize) -> usize { BASES + rows * ROW_LEN }

impl FnRow {
    fn columns(&self) -> Result<[u64; COLUMNS.len()], WireError> {
        let mut c = [0; COLUMNS.len()];
        (c[0], c[1], c[EDGE_LEN], c[LINE_LEN]) = (self.node.into(), self.name.into(), self.edge_len.into(), self.line_len.into());
        match self.place {
            FnPlace::Absent => c[2] = ABSENT,
            FnPlace::Alias(target) => (c[2], c[11]) = (ALIAS, target.into()),
            FnPlace::Code { verdict: v, stamp, align, frame_size, entry, offset, record_len, code_len, unwind_len } => {
                let stamp = u16::try_from(stamp).map_err(|_| WireError::Overflow { field: "stamp index" })?;
                c[2..EDGE_LEN].copy_from_slice(&[CODE, v.tier as u64, v.mode as u64, v.flags().into(), align.trailing_zeros().into(), stamp.into(),
                    v.profile_gen, frame_size.into(), entry.into(), offset, record_len.into(), code_len.into(), unwind_len.into()]);
            }
        }
        Ok(c)
    }

    /// Appends a block. The rows' edge and line spans follow each other.
    pub(super) fn encode_block(rows: &[FnRow], w: &mut Vec<u8>) -> Result<(), WireError> {
        let Some(first) = rows.first() else { return Err(WireError::Invalid { field: "function block" }) };
        w.put_u64(first.edge_off)?;
        w.put_u64(first.line_off)?;
        let columns = rows.iter().map(FnRow::columns).collect::<Result<Vec<_>, _>>()?;
        for (c, width) in COLUMNS.into_iter().enumerate() {
            for byte in 0..width {
                for row in &columns { w.put_u8((row[c] >> (8 * byte)) as u8)?; }
            }
        }
        Ok(())
    }

    /// Row `i` of a decoded block of `rows` rows.
    pub(super) fn decode(block: &[u8], rows: usize, i: usize, limits: &Limits) -> Result<Self, WireError> {
        require(block.len() == block_len(rows) && i < rows, "function row")?;
        let mut at = BASES;
        let mut starts = [0; COLUMNS.len()];
        for (start, width) in starts.iter_mut().zip(COLUMNS) {
            *start = at;
            at += width * rows;
        }
        let get = |c: usize, i: usize| (0..COLUMNS[c]).fold(0u64, |v, byte| v | u64::from(block[starts[c] + byte * rows + i]) << (8 * byte));
        let mut bases = WireReader::new(block);
        // The lengths before row `i`, a plane at a time: 1,023 of 32 bits never wrap 64.
        let offset = |base: u64, c: usize| {
            let sum = (0..COLUMNS[c]).map(|byte| block[starts[c] + byte * rows..][..i].iter().map(|&b| u64::from(b)).sum::<u64>() << (8 * byte)).sum::<u64>();
            base.checked_add(sum).ok_or(WireError::Overflow { field: "function span" })
        };
        let (edge_off, line_off) = (offset(bases.u64()?, EDGE_LEN)?, offset(bases.u64()?, LINE_LEN)?);
        let c: [u64; COLUMNS.len()] = core::array::from_fn(|c| get(c, i));
        let place = match c[2] {
            ABSENT => FnPlace::Absent,
            ALIAS => FnPlace::Alias(below(c[11], limits.fns, "alias target")?),
            CODE => {
                require(c[6] < 32, "code align")?;
                FnPlace::Code { verdict: Verdict::from_wire(c[3] as u8, c[4] as u8, c[5] as u8, c[8])?, stamp: below(c[7], limits.stamps, "stamp index")?,
                    align: 1 << c[6], frame_size: c[9] as u32, entry: c[10] as u32, offset: c[11], record_len: c[12] as u32, code_len: c[13] as u32,
                    unwind_len: c[14] as u32 }
            }
            tag => return Err(WireError::UnknownTag { field: "function class", tag }),
        };
        let row = FnRow { node: below(c[0], limits.nodes, "identity node")?, name: below(c[1], limits.strings, "function name")?, place, edge_off,
            edge_len: c[EDGE_LEN] as u32, line_off, line_len: c[LINE_LEN] as u32 };
        // The columns a class does not use are zero.
        require(row.columns()? == c, "function row")?;
        Ok(row)
    }
}
