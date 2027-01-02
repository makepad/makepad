//! Policies from memory or from a file on a block device, taken only if they fit this robot.
//!
//! The device is only ever read: [`BlockReader`] has no way to write.

use duck_ctl::{check_policy, DuckController, MlpPolicy, PolicyError, PolicySlot};
use dxl2::HalfDuplexSerial;

/// Whole sectors of a disk or a partition.
pub trait BlockReader {
    type Error;
    fn sector_size(&self) -> u32;
    fn sector_count(&self) -> u64;
    /// Fills `out`, which is a whole number of sectors.
    fn read_sectors(&mut self, first: u64, out: &mut [u8]) -> Result<(), Self::Error>;
}

/// A run of sectors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Extent {
    pub first: u64,
    pub sectors: u32,
}

/// Where a file system says that a file lies, in the file's order and without holes.
#[derive(Clone, Copy, Debug)]
pub struct FileSlice<'e> {
    pub extents: &'e [Extent],
    /// In bytes.
    pub len: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadError<E = core::convert::Infallible> {
    /// It is broken, or not for this robot.
    Policy(PolicyError),
    /// Another policy has that slot.
    SlotTaken,
    /// The extents do not hold the file, or lie outside the device.
    BadExtents,
    /// It takes this much memory.
    NoRoom(usize),
    Device(E),
}

#[derive(Clone, Copy)]
struct Admitted<'a> {
    name: &'a str,
    net: MlpPolicy<'a>,
}

/// The policies that passed, and the memory that those from files lie in.
pub struct PolicyStore<'a> {
    room: &'a mut [u8],
    admitted: [Option<Admitted<'a>>; PolicySlot::COUNT],
}

fn admit(file: &[u8]) -> Result<MlpPolicy<'_>, PolicyError> {
    let net = MlpPolicy::from_onnx(file)?;
    // 61 observations, 14 actions, and what the file says about its robot.
    check_policy(&net)?;
    Ok(net)
}

impl<'a> PolicyStore<'a> {
    /// `room` is for files. Policies that are in memory already need none.
    pub fn new(room: &'a mut [u8]) -> Self {
        Self { room, admitted: [None; PolicySlot::COUNT] }
    }

    /// The slot of a policy file by its name. `velstand` walks and stands in one.
    pub fn slot_of(name: &str) -> Option<PolicySlot> {
        match name.strip_suffix(".onnx").unwrap_or(name) {
            "velstand" | "walk" => Some(PolicySlot::Walk),
            "stand" => Some(PolicySlot::Stand),
            "standup" => Some(PolicySlot::StandUp),
            _ => None,
        }
    }

    fn free(&self, slot: PolicySlot) -> Result<(), LoadError> {
        if self.admitted[slot as usize].is_some() { Err(LoadError::SlotTaken) } else { Ok(()) }
    }

    /// Whether [`Self::add`] would take a file, for one that is not yet where it is to stay.
    pub fn check(file: &[u8]) -> Result<(), LoadError> {
        admit(file).map(|_| ()).map_err(LoadError::Policy)
    }

    pub fn add(&mut self, slot: PolicySlot, name: &'a str, file: &'a [u8]) -> Result<(), LoadError> {
        self.free(slot)?;
        self.admitted[slot as usize] = Some(Admitted { name, net: admit(file).map_err(LoadError::Policy)? });
        Ok(())
    }

    /// Reads a file and takes it like [`Self::add`]. One that is refused gives its memory back.
    pub fn add_file<R: BlockReader>(&mut self, slot: PolicySlot, name: &'a str, disk: &mut R, file: &FileSlice) -> Result<(), LoadError<R::Error>> {
        self.free(slot).map_err(|_| LoadError::SlotTaken)?;
        let bytes = read_file(disk, file, self.room)?;
        admit(&self.room[..file.len]).map_err(LoadError::Policy)?;
        let (taken, room) = core::mem::take(&mut self.room).split_at_mut(bytes);
        self.room = room;
        let net = admit(&taken[..file.len]).map_err(LoadError::Policy)?;
        self.admitted[slot as usize] = Some(Admitted { name, net });
        Ok(())
    }

    /// Gives all of them to the controller, which runs them from here.
    pub fn install<S: HalfDuplexSerial>(&'a self, duck: &mut DuckController<'a, S>) -> Result<(), PolicyError> {
        const SLOTS: [PolicySlot; PolicySlot::COUNT] = [
            PolicySlot::Walk, PolicySlot::Stand, PolicySlot::StandUp, PolicySlot::SitToggle, PolicySlot::GroundPick, PolicySlot::KickLeft,
            PolicySlot::KickRight,
        ];
        for slot in SLOTS {
            if let Some(policy) = &self.admitted[slot as usize] {
                duck.load(slot, policy.name, &policy.net)?;
            }
        }
        Ok(())
    }
}

/// Reads a file's sectors to the front of `room` and returns their length in bytes.
fn read_file<R: BlockReader>(disk: &mut R, file: &FileSlice, room: &mut [u8]) -> Result<usize, LoadError<R::Error>> {
    let (sector, count) = (disk.sector_size() as usize, disk.sector_count());
    let sectors = file.extents.iter().try_fold(0usize, |sum, extent| {
        let end = extent.first.checked_add(u64::from(extent.sectors))?;
        if end <= count { sum.checked_add(extent.sectors as usize) } else { None }
    });
    let needed = if sector == 0 || file.len == 0 { None } else { Some(file.len.div_ceil(sector)) };
    if needed.is_none() || needed != sectors {
        return Err(LoadError::BadExtents);
    }
    let bytes = file.len.checked_next_multiple_of(sector).ok_or(LoadError::BadExtents)?;
    let mut rest = room.get_mut(..bytes).ok_or(LoadError::NoRoom(bytes))?;
    for extent in file.extents {
        let (part, after) = rest.split_at_mut(extent.sectors as usize * sector);
        disk.read_sectors(extent.first, part).map_err(LoadError::Device)?;
        rest = after;
    }
    Ok(bytes)
}
