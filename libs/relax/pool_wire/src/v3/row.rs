//! FNS: per function columns, [`FN_ROWS`] rows to a block, each column stored a byte plane at a
//! time (every row's lowest byte, then every row's next), which compresses and still reads one
//! row without the others.

use super::*;
use super::model::{Limits, Verdict};

/// Column widths: node, name, class, tier, mode, flags, log2 align, stamp, profile generation,
/// frame size, entry, place, record length, code length, unwind length, edge offset and length,
/// line offset and length.
const COLUMNS: [usize; 19] = [4, 4, 1, 1, 1, 1, 1, 2, 8, 4, 4, 8, 4, 4, 4, 8, 4, 8, 4];
const ROW_LEN: usize = 75;
/// Where each column starts in a block of one row.
const STARTS: [usize; COLUMNS.len()] = {
    let (mut starts, mut c) = ([0; COLUMNS.len()], 1);
    while c < COLUMNS.len() {
        starts[c] = starts[c - 1] + COLUMNS[c - 1];
        c += 1;
    }
    starts
};
/// The first column after those of the place.
const SPANS: usize = 15;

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
pub(super) const fn block_len(rows: usize) -> usize { rows * ROW_LEN }

impl FnRow {
    fn columns(&self) -> Result<[u64; COLUMNS.len()], WireError> {
        let mut c = [0; COLUMNS.len()];
        (c[0], c[1]) = (self.node.into(), self.name.into());
        c[SPANS..].copy_from_slice(&[self.edge_off, self.edge_len.into(), self.line_off, self.line_len.into()]);
        match self.place {
            FnPlace::Absent => c[2] = ABSENT,
            FnPlace::Alias(target) => (c[2], c[11]) = (ALIAS, target.into()),
            FnPlace::Code { verdict: v, stamp, align, frame_size, entry, offset, record_len, code_len, unwind_len } => {
                let stamp = u16::try_from(stamp).map_err(|_| WireError::Overflow { field: "stamp index" })?;
                c[2..SPANS].copy_from_slice(&[CODE, v.tier as u64, v.mode as u64, v.flags().into(), align.trailing_zeros().into(), stamp.into(),
                    v.profile_gen, frame_size.into(), entry.into(), offset, record_len.into(), code_len.into(), unwind_len.into()]);
            }
        }
        Ok(c)
    }

    /// Appends a block.
    pub(super) fn encode_block(rows: &[FnRow], w: &mut Vec<u8>) -> Result<(), WireError> {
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
        let get = |c: usize| (0..COLUMNS[c]).fold(0u64, |v, byte| v | u64::from(block[(STARTS[c] + byte) * rows + i]) << (8 * byte));
        let c: [u64; COLUMNS.len()] = core::array::from_fn(get);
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
        let row = FnRow { node: below(c[0], limits.nodes, "identity node")?, name: below(c[1], limits.strings, "function name")?, place,
            edge_off: c[SPANS], edge_len: c[SPANS + 1] as u32, line_off: c[SPANS + 2], line_len: c[SPANS + 3] as u32 };
        // The columns a class does not use are zero. Code uses them all.
        require(c[2] == CODE || row.columns()? == c, "function row")?;
        Ok(row)
    }
}
