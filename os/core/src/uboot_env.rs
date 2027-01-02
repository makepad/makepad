//! A U-Boot environment in its single-copy format: checked reads and CRC-correct edits.
//!
//! ```text
//!   0      CRC-32 (IEEE), little-endian, of every byte after it
//!   4      `KEY=VALUE` entries, each ended by a NUL; one more NUL ends the list
//!   ...    padding, of any value, under the CRC too
//! ```
//!
//! An empty environment holds two NULs at 4. The redundant format has a flag byte before its
//! entries that its CRC leaves out, so its CRC fails here and it is never edited.
//!
//! Every edit first validates the whole environment, and one that is refused changes nothing. An edit
//! works on a copy in memory. `PatchSummary` names the 512-byte sectors that differ from the medium,
//! for an environment that starts on a sector. When only the first does, one sector write moves the
//! medium from the old valid environment to the new one.
//!
//! `UbootEnv` adds the two-slot boot contract on top: what the loader will do with the slots, and the one
//! counter a MakepadOS in slot A may set, never without a way back to slot B.
//!
//! Cost: the CRC runs over the environment once to validate and once more for a change. Each key is
//! compared with those before it, a few thousand comparisons for an ordinary environment.
#![forbid(unsafe_code)]

use crate::lz4_boot::crc32_ieee;

/// The unit a `PatchSummary` counts in.
pub const SECTOR_LEN: usize = 512;
/// Bytes of the CRC before the first entry.
const ENTRIES_AT: usize = 4;
const MIN_LEN: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvError {
    /// Shorter than any environment.
    TooShort,
    BadCrc,
    /// The entries run to the end without the closing NUL.
    NoTerminator,
    /// An entry without `=`, or with nothing before it.
    MalformedEntry,
    DuplicateKey,
    /// The key asked for is empty, or has a NUL or `=` in it.
    InvalidKey,
    /// The new value has a NUL in it.
    InvalidValue,
    KeyNotFound,
    /// The new value is not as long as the old one.
    LengthMismatch,
    /// The value is neither decimal digits nor `0x` and hexadecimal digits.
    NotACounter,
    /// The entries would not fit.
    NoSpace,
    /// Slot A may get no attempt or one, never more.
    TooManyAttempts,
    /// `BOOT_ORDER` does not name both slots.
    OrderLacksSlot,
    /// Slot B has no attempt left to fall back on.
    NoFallbackAttempts,
}

/// Where a value is, and what an edit changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PatchSummary {
    /// Whether any byte changed. When not, nothing needs writing.
    pub changed: bool,
    pub value_offset: usize,
    pub value_len: usize,
    /// The sector of the CRC, which every change rewrites.
    pub crc_sector: usize,
    /// The sectors of the value. After `set_rewrite` changed its length, those of everything that
    /// moved or was cleared with it.
    pub value_sector_first: usize,
    pub value_sector_last: usize,
    /// The whole edit lies in the CRC's sector.
    pub single_sector_atomic: bool,
}

impl PatchSummary {
    /// `first..=last` are the bytes the edit may change besides the CRC.
    fn new(changed: bool, value_offset: usize, value_len: usize, first: usize, last: usize) -> Self {
        let (value_sector_first, value_sector_last) = (first / SECTOR_LEN, last / SECTOR_LEN);
        Self { changed, value_offset, value_len, crc_sector: 0, value_sector_first, value_sector_last, single_sector_atomic: value_sector_last == 0 }
    }
}

/// An entry, by its offsets in the environment.
#[derive(Clone, Copy)]
struct Entry {
    start: usize,
    value: usize,
    /// Its NUL.
    end: usize,
}

impl Entry {
    fn key(self, env: &[u8]) -> &[u8] { &env[self.start..self.value - 1] }

    fn summary(self, changed: bool) -> PatchSummary {
        let len = self.end - self.value;
        let last = if len == 0 { self.value.saturating_sub(1) } else { self.value + len - 1 };
        PatchSummary::new(changed, self.value, len, self.value.min(last), last)
    }
}

/// The entry that starts at `at`, or `None` at the list's closing NUL.
fn entry_at(env: &[u8], at: usize) -> Result<Option<Entry>, EnvError> {
    let rest = &env[at..];
    let nul = rest.iter().position(|&b| b == 0).ok_or(EnvError::NoTerminator)?;
    if nul == 0 {
        // (an empty list has no entry whose NUL would be the first of the two)
        return if at == ENTRIES_AT && rest.get(1) != Some(&0) { Err(EnvError::NoTerminator) } else { Ok(None) };
    }
    match rest[..nul].iter().position(|&b| b == b'=') {
        None | Some(0) => Err(EnvError::MalformedEntry),
        Some(eq) => Ok(Some(Entry { start: at, value: at + eq + 1, end: at + nul })),
    }
}

/// Validates `env`, and returns the entry of `key` and the offset of the closing NUL.
fn scan(env: &[u8], key: &[u8]) -> Result<(Option<Entry>, usize), EnvError> {
    if env.len() < MIN_LEN { return Err(EnvError::TooShort); }
    let (crc, entries) = env.split_at(ENTRIES_AT);
    if crc != crc32_ieee(entries).to_le_bytes() { return Err(EnvError::BadCrc); }
    let (mut found, mut at) = (None, ENTRIES_AT);
    while let Some(entry) = entry_at(env, at)? {
        let name = entry.key(env);
        let mut before = ENTRIES_AT;
        while before < at {
            let Some(other) = entry_at(env, before)? else { break };
            if other.key(env) == name { return Err(EnvError::DuplicateKey); }
            before = other.end + 1;
        }
        if name == key { found = Some(entry); }
        at = entry.end + 1;
    }
    Ok((found, at))
}

fn find(env: &[u8], key: &[u8]) -> Result<(Option<Entry>, usize), EnvError> {
    if key.is_empty() || key.iter().any(|&b| b == 0 || b == b'=') { return Err(EnvError::InvalidKey); }
    scan(env, key)
}

fn write_crc(env: &mut [u8]) {
    let crc = crc32_ieee(&env[ENTRIES_AT..]);
    env[..ENTRIES_AT].copy_from_slice(&crc.to_le_bytes());
}

/// Whether `env` has a right CRC and a closed list of well-formed entries with distinct keys.
pub fn validate(env: &[u8]) -> Result<(), EnvError> {
    // (no entry has an empty key)
    scan(env, b"").map(drop)
}

/// The value of `key` in a valid environment.
pub fn get<'a>(env: &'a [u8], key: &[u8]) -> Result<Option<&'a [u8]>, EnvError> {
    Ok(find(env, key)?.0.map(|e| &env[e.value..e.end]))
}

/// Replaces the value of `key` by one of the same length, so that no other entry moves.
pub fn set_in_place_same_len(env: &mut [u8], key: &[u8], new_val: &[u8]) -> Result<PatchSummary, EnvError> {
    if new_val.contains(&0) { return Err(EnvError::InvalidValue); }
    let entry = find(env, key)?.0.ok_or(EnvError::KeyNotFound)?;
    let value = &mut env[entry.value..entry.end];
    if value.len() != new_val.len() { return Err(EnvError::LengthMismatch); }
    let changed = value != new_val;
    if changed {
        value.copy_from_slice(new_val);
        write_crc(env);
    }
    Ok(entry.summary(changed))
}

/// Where the digits of a boot counter start, and their radix.
fn counter_digits(value: &[u8]) -> Result<(usize, u32), EnvError> {
    let hex = value.starts_with(b"0x") || value.starts_with(b"0X");
    let (at, radix) = if hex { (2, 16) } else { (0, 10) };
    let digits = &value[at..];
    if digits.is_empty() || !digits.iter().all(|&b| char::from(b).is_digit(radix)) { return Err(EnvError::NotACounter); }
    Ok((at, radix))
}

fn counter(value: &[u8]) -> Result<u32, EnvError> {
    let (at, radix) = counter_digits(value)?;
    value[at..].iter().try_fold(0u32, |n, &b| n.checked_mul(radix)?.checked_add(char::from(b).to_digit(radix)?))
        .ok_or(EnvError::NotACounter)
}

/// Sets the boot counter `key` to zero in the form it is stored in: `3` becomes `0`, `0x3` becomes
/// `0x0`, `12` becomes `00`. Hexadecimal digits without `0x` are refused, as they may be a word.
pub fn zero_boot_attempts_in_place(env: &mut [u8], key: &[u8]) -> Result<PatchSummary, EnvError> {
    let entry = find(env, key)?.0.ok_or(EnvError::KeyNotFound)?;
    let value = &mut env[entry.value..entry.end];
    let (at, _) = counter_digits(value)?;
    let digits = &mut value[at..];
    let changed = digits.iter().any(|&b| b != b'0');
    if changed {
        digits.fill(b'0');
        write_crc(env);
    }
    Ok(entry.summary(changed))
}

/// Sets `key` to a value of any length, adding it after the last entry if it is new. The other
/// entries keep their order. A change of length clears everything behind the list.
pub fn set_rewrite(env: &mut [u8], key: &[u8], new_val: &[u8]) -> Result<PatchSummary, EnvError> {
    if new_val.contains(&0) { return Err(EnvError::InvalidValue); }
    let (entry, list_end) = find(env, key)?;
    if entry.is_some_and(|e| e.end - e.value == new_val.len()) {
        return set_in_place_same_len(env, key, new_val);
    }
    let (first, value, new_end) = match entry {
        Some(e) => {
            let shrunk = list_end - (e.end - e.value);
            let new_end = shrunk.checked_add(new_val.len()).ok_or(EnvError::NoSpace)?;
            (e.value, e.value, new_end)
        }
        None => {
            let value = list_end.checked_add(key.len()).and_then(|v| v.checked_add(1)).ok_or(EnvError::NoSpace)?;
            let new_end = value.checked_add(new_val.len()).and_then(|v| v.checked_add(1)).ok_or(EnvError::NoSpace)?;
            (list_end, value, new_end)
        }
    };
    if new_end >= env.len() { return Err(EnvError::NoSpace); }
    let byte_after = |i: usize| -> u8 {
        match entry {
            Some(e) => {
                let tail = value + new_val.len();
                if i < tail { new_val[i - value] }
                else if i < new_end { env[e.end + (i - tail)] }
                else { 0 }
            }
            None => {
                if i < value - 1 { key[i - list_end] }
                else if i == value - 1 { b'=' }
                else if i < new_end - 1 { new_val[i - value] }
                else { 0 }
            }
        }
    };
    let (mut diff_first, mut diff_last) = (None, 0);
    for i in first..env.len() {
        if env[i] != byte_after(i) {
            if diff_first.is_none() { diff_first = Some(i); }
            diff_last = i;
        }
    }
    match entry {
        Some(e) => env.copy_within(e.end..list_end, value + new_val.len()),
        None => {
            env[list_end..value - 1].copy_from_slice(key);
            env[value - 1] = b'=';
            env[new_end - 1] = 0;
        }
    }
    env[value..value + new_val.len()].copy_from_slice(new_val);
    env[new_end..].fill(0);
    write_crc(env);
    let (first_changed, last_changed) = match diff_first {
        Some(f) => (f, diff_last),
        None => (0, 0),
    };
    Ok(PatchSummary::new(true, value, new_val.len(), first_changed, last_changed))
}

// --- The two-slot boot contract --------------------------------------------------------------------

/// The environment of the RK3566 boards.
pub const ENV_BYTES: usize = 32_768;
pub const ENV_SECTORS: usize = ENV_BYTES / SECTOR_LEN;
const _: () = assert!(ENV_SECTORS == u64::BITS as usize);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BootSlot { A, B }

/// What the loader reads to choose a slot. A variable that is not stored is `None`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BootState {
    pub order_has_a: bool,
    pub order_has_b: bool,
    pub boot_a_left: Option<u32>,
    pub boot_b_left: Option<u32>,
    /// The slot the loader chose last, `None` also when it is neither.
    pub rauc_slot: Option<BootSlot>,
}

/// The sectors an edit changed: bit n is the 512 bytes at n * 512. Empty when nothing needs writing.
///
/// Only an edit within one sector can be stored without a moment in which the medium holds no valid
/// environment. The loader answers an invalid one with its defaults, which do not name slot B.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DirtySectors {
    pub mask: u64,
}

impl DirtySectors {
    pub const fn is_empty(self) -> bool { self.mask == 0 }
    /// One sector write stores the edit.
    pub const fn is_single_sector(self) -> bool { self.mask.is_power_of_two() }
}

pub struct UbootEnv;

impl UbootEnv {
    /// Checks the whole environment and reads the slot variables. A counter that is not a number is an
    /// error, as the loader's arithmetic on it is anyone's guess.
    pub fn validate(buf: &[u8; ENV_BYTES]) -> Result<BootState, EnvError> {
        Self::read(buf).map(|(state, _)| state)
    }

    /// The state, and the entry of `BOOT_A_LEFT`.
    fn read(buf: &[u8; ENV_BYTES]) -> Result<(BootState, Option<Entry>), EnvError> {
        scan(buf, b"")?;
        let (mut state, mut left_a, mut at) = (BootState::default(), None, ENTRIES_AT);
        while let Some(entry) = entry_at(buf, at)? {
            let value = &buf[entry.value..entry.end];
            match entry.key(buf) {
                b"BOOT_ORDER" => {
                    // (the loader's shell splits words at spaces)
                    for slot in value.split(|&b| b == b' ') {
                        state.order_has_a |= slot == b"A";
                        state.order_has_b |= slot == b"B";
                    }
                }
                b"BOOT_A_LEFT" => {
                    state.boot_a_left = Some(counter(value)?);
                    left_a = Some(entry);
                }
                b"BOOT_B_LEFT" => state.boot_b_left = Some(counter(value)?),
                b"rauc_slot" => state.rauc_slot = match value { b"A" => Some(BootSlot::A), b"B" => Some(BootSlot::B), _ => None },
                _ => {}
            }
            at = entry.end + 1;
        }
        Ok((state, left_a))
    }

    /// Gives slot A no attempt (the next reset starts slot B) or exactly one. Refuses, and changes
    /// nothing, unless the order names both slots and slot B has an attempt left.
    ///
    /// The counter keeps the form and length it is stored in (`0x0` becomes `0x1`), so no other byte
    /// than its digits and the CRC changes. Writing `1` for `0x0` would move every later entry, and a
    /// power cut between those sector writes would lose the environment and slot B with it.
    pub fn set_boot_a_left(buf: &mut [u8; ENV_BYTES], left: u8) -> Result<DirtySectors, EnvError> {
        if left > 1 { return Err(EnvError::TooManyAttempts); }
        let (state, entry) = Self::read(buf)?;
        if !(state.order_has_a && state.order_has_b) { return Err(EnvError::OrderLacksSlot); }
        if state.boot_b_left.unwrap_or(0) == 0 { return Err(EnvError::NoFallbackAttempts); }
        let entry = entry.ok_or(EnvError::KeyNotFound)?;
        let (digits, _) = counter_digits(&buf[entry.value..entry.end])?;
        let mut mask = 0;
        for i in entry.value + digits..entry.end {
            let digit = if i == entry.end - 1 { b'0' + left } else { b'0' };
            if buf[i] != digit {
                buf[i] = digit;
                mask |= 1 << (i / SECTOR_LEN);
            }
        }
        if mask != 0 {
            write_crc(buf);
            mask |= 1;
            Self::validate(buf)?;
        }
        Ok(DirtySectors { mask })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENV_LEN: usize = 32 << 10;
    const SLOTS: [&str; 5] = ["BOOT_A_LEFT=3", "BOOT_B_LEFT=3", "BOOT_ORDER=A B", "bootargs=console=ttyS2 quiet", "empty="];

    /// An environment of `entries`, the first one `filler` bytes long when that is not 0.
    fn env<const N: usize>(filler: usize, entries: &[&str], pad: u8) -> [u8; N] {
        let mut env = [pad; N];
        let mut at = ENTRIES_AT;
        if filler != 0 {
            env[at..at + filler].fill(b'x');
            env[at + 1] = b'=';
            env[at + filler] = 0;
            at += filler + 1;
        }
        for e in entries {
            env[at..at + e.len()].copy_from_slice(e.as_bytes());
            env[at + e.len()] = 0;
            at += e.len() + 1;
        }
        if at == ENTRIES_AT { env[at] = 0; at += 1; }
        env[at] = 0;
        write_crc(&mut env);
        env
    }

    /// An environment of these raw bytes after a right CRC.
    fn raw<const N: usize>(bytes: &[u8]) -> [u8; N] {
        let mut env = [0xff; N];
        env[ENTRIES_AT..ENTRIES_AT + bytes.len()].copy_from_slice(bytes);
        write_crc(&mut env);
        env
    }

    #[test]
    fn uboot_env_reads_valid_environments() {
        // The CRC-32 check value, so the format does not rest on its own writer.
        let mut known = *b"\0\0\0\x00123456789";
        write_crc(&mut known);
        assert_eq!(known[..4], 0xcbf4_3926u32.to_le_bytes());

        for pad in [0, 0xff] {
            let e: [u8; ENV_LEN] = env(0, &SLOTS, pad);
            validate(&e).unwrap();
            assert_eq!(get(&e, b"BOOT_ORDER"), Ok(Some(&b"A B"[..])));
            assert_eq!(get(&e, b"bootargs"), Ok(Some(&b"console=ttyS2 quiet"[..])));
            assert_eq!(get(&e, b"empty"), Ok(Some(&b""[..])));
            assert_eq!(get(&e, b"BOOT_A"), Ok(None));
            assert_eq!(get(&e, b"BOOT_A_LEFT=3"), Err(EnvError::InvalidKey));
            assert_eq!(get(&e, b""), Err(EnvError::InvalidKey));
            let none: [u8; 64] = env(0, &[], pad);
            validate(&none).unwrap();
            assert_eq!(get(&none, b"a"), Ok(None));
        }
        // the list may end with the last byte
        validate(&raw::<9>(b"a=1\0\0")).unwrap();
    }

    #[test]
    fn uboot_env_refuses_damage_and_leaves_it_alone() {
        let good: [u8; ENV_LEN] = env(0, &SLOTS, 0);
        let mut flipped = good;
        flipped[ENV_LEN - 1] ^= 1;
        // the redundant format: a flag byte outside the CRC
        let mut redundant = good;
        redundant.copy_within(4..ENV_LEN - 1, 5);
        redundant[4] = 1;
        let crc = crc32_ieee(&redundant[5..]);
        redundant[..4].copy_from_slice(&crc.to_le_bytes());
        for (bytes, error) in [
            (&good[..7], EnvError::TooShort),
            (&good[..ENV_LEN / 2], EnvError::BadCrc),
            (&flipped[..], EnvError::BadCrc),
            (&redundant[..], EnvError::BadCrc),
            (&raw::<16>(b"a=1\0b=2\0"), EnvError::NoTerminator),
            (&raw::<8>(b"a=1\0"), EnvError::NoTerminator),
            (&raw::<8>(b"a=12"), EnvError::NoTerminator),
            (&raw::<16>(b"\0"), EnvError::NoTerminator),
            (&raw::<16>(b"a=1\0b\0\0"), EnvError::MalformedEntry),
            (&raw::<16>(b"=1\0\0"), EnvError::MalformedEntry),
            (&raw::<24>(b"a=1\0b=2\0a=3\0\0"), EnvError::DuplicateKey),
        ] {
            assert_eq!(validate(bytes), Err(error));
            assert_eq!(get(bytes, b"a"), Err(error));
            let mut copy = [0; ENV_LEN];
            let copy = &mut copy[..bytes.len()];
            copy.copy_from_slice(bytes);
            assert_eq!(set_in_place_same_len(copy, b"a", b"0"), Err(error));
            assert_eq!(zero_boot_attempts_in_place(copy, b"a"), Err(error));
            assert_eq!(set_rewrite(copy, b"a", b"00"), Err(error));
            assert!(copy == bytes);
        }
    }

    #[test]
    fn uboot_env_zeroes_a_counter_in_the_first_sector_alone() {
        for (stored, zero) in [("3", "0"), ("1", "0"), ("0x3", "0x0"), ("0x1", "0x0"), ("0XfF", "0X00"), ("12", "00")] {
            let mut entry = [0; 20];
            entry[..12].copy_from_slice(b"BOOT_A_LEFT=");
            entry[12..12 + stored.len()].copy_from_slice(stored.as_bytes());
            let entry = core::str::from_utf8(&entry[..12 + stored.len()]).unwrap();
            let before: [u8; ENV_LEN] = env(0, &[entry, SLOTS[1], SLOTS[2]], 0xff);
            let mut e = before;
            let done = zero_boot_attempts_in_place(&mut e, b"BOOT_A_LEFT").unwrap();
            assert_eq!(done, PatchSummary { changed: true, value_offset: 16, value_len: stored.len(), crc_sector: 0,
                value_sector_first: 0, value_sector_last: 0, single_sector_atomic: true });
            assert_eq!(get(&e, b"BOOT_A_LEFT"), Ok(Some(zero.as_bytes())));
            assert_eq!(get(&e, b"BOOT_B_LEFT"), Ok(Some(&b"3"[..])));
            assert!(e[4..16] == before[4..16] && e[16 + stored.len()..] == before[16 + stored.len()..]);
            let once = e;
            assert_eq!(zero_boot_attempts_in_place(&mut e, b"BOOT_A_LEFT"), Ok(PatchSummary { changed: false, ..done }));
            assert!(e == once);
        }
    }

    #[test]
    fn uboot_env_edits_refuse_what_they_cannot_store() {
        let before: [u8; 128] = env(0, &["word=abc", "hex=0x", "mixed=3a", "sign=-1", "empty=", "n=3"], 0);
        let mut e = before;
        for key in [&b"word"[..], b"hex", b"mixed", b"sign", b"empty"] {
            assert_eq!(zero_boot_attempts_in_place(&mut e, key), Err(EnvError::NotACounter));
        }
        assert_eq!(zero_boot_attempts_in_place(&mut e, b"none"), Err(EnvError::KeyNotFound));
        assert_eq!(set_in_place_same_len(&mut e, b"none", b"1"), Err(EnvError::KeyNotFound));
        assert_eq!(set_in_place_same_len(&mut e, b"n", b"10"), Err(EnvError::LengthMismatch));
        assert_eq!(set_in_place_same_len(&mut e, b"n", b"\0"), Err(EnvError::InvalidValue));
        assert_eq!(set_rewrite(&mut e, b"n", b"1\x002"), Err(EnvError::InvalidValue));
        assert_eq!(set_rewrite(&mut e, b"n=", b"1"), Err(EnvError::InvalidKey));
        assert!(e == before);
        // a value may hold `=`
        assert!(set_in_place_same_len(&mut e, b"word", b"a=b").unwrap().changed);
        assert_eq!(get(&e, b"word"), Ok(Some(&b"a=b"[..])));
    }

    #[test]
    fn uboot_env_names_every_sector_of_a_value() {
        // The counter's value starts 17 bytes past the filler's length.
        for (filler, entry, sectors) in [(493, "BOOT_A_LEFT=3", (0, 0)), (494, "BOOT_A_LEFT=3", (0, 0)),
            (495, "BOOT_A_LEFT=3", (1, 1)), (494, "BOOT_A_LEFT=12", (0, 1)), (1400, "BOOT_A_LEFT=3", (2, 2))] {
            let mut e: [u8; ENV_LEN] = env(filler, &[entry], 0);
            let done = zero_boot_attempts_in_place(&mut e, b"BOOT_A_LEFT").unwrap();
            assert_eq!((done.value_sector_first, done.value_sector_last), sectors, "{filler} {entry}");
            assert_eq!(done.single_sector_atomic, done.value_offset + done.value_len <= SECTOR_LEN);
            validate(&e).unwrap();
        }
    }

    #[test]
    fn uboot_env_rewrites_values_of_other_lengths() {
        let mut e: [u8; 1024] = env(0, &["a=1", "b=22", "c=3"], 0);
        for (key, value, list) in [
            (&b"b"[..], &b"4444"[..], &b"a=1\0b=4444\0c=3\0\0"[..]),
            (b"b", b"", b"a=1\0b=\0c=3\0\0"),
            (b"c", b"x=y", b"a=1\0b=\0c=x=y\0\0"),
            (b"d", b"5", b"a=1\0b=\0c=x=y\0d=5\0\0"),
            (b"a", b"9", b"a=9\0b=\0c=x=y\0d=5\0\0"),
        ] {
            let done = set_rewrite(&mut e, key, value).unwrap();
            assert!(done.changed && done.single_sector_atomic);
            assert_eq!(&e[done.value_offset..done.value_offset + done.value_len], value);
            assert!(e[4..].starts_with(list) && e[4 + list.len()..].iter().all(|&b| b == 0));
            validate(&e).unwrap();
        }
        assert!(!set_rewrite(&mut e, b"a", b"9").unwrap().changed);

        // Padding that is cleared, and entries that move, count as written.
        let mut padded: [u8; 1024] = env(0, &["a=1"], 0xff);
        let done = set_rewrite(&mut padded, b"a", b"12").unwrap();
        assert_eq!((done.value_sector_first, done.value_sector_last, done.single_sector_atomic), (0, 1, false));
        let mut long: [u8; 1024] = env(600, &["a=1"], 0);
        assert!(!set_rewrite(&mut long, b"x", b"1").unwrap().single_sector_atomic);
        assert_eq!(get(&long, b"a"), Ok(Some(&b"1"[..])));

        let mut empty: [u8; 64] = env(0, &[], 0xff);
        set_rewrite(&mut empty, b"k", b"v").unwrap();
        assert!(empty[4..].starts_with(b"k=v\0\0"));
        validate(&empty).unwrap();

        // Growing into a zero-padded byte 510 whose closing NUL sits on already-zero byte 512 only changes sector 0.
        let mut edge: [u8; 1024] = env(506, &[], 0);
        let before_tail: [u8; SECTOR_LEN] = edge[SECTOR_LEN..].try_into().unwrap();
        let grown = [b'x'; 505];
        let done = set_rewrite(&mut edge, b"x", &grown).unwrap();
        assert_eq!((done.value_sector_first, done.value_sector_last, done.single_sector_atomic), (0, 0, true));
        assert_eq!(&edge[SECTOR_LEN..], &before_tail[..]);
        validate(&edge).unwrap();

        // Empty value at exact offset 512 satisfies offset + len <= 512; at 513 does not.
        let mut at_512: [u8; 1024] = env(505, &["e="], 0);
        let done = set_in_place_same_len(&mut at_512, b"e", b"").unwrap();
        assert_eq!((done.value_offset, done.value_len, done.single_sector_atomic), (512, 0, true));
        let mut at_513: [u8; 1024] = env(506, &["e="], 0);
        let done = set_in_place_same_len(&mut at_513, b"e", b"").unwrap();
        assert_eq!((done.value_offset, done.value_len, done.single_sector_atomic), (513, 0, false));
    }

    #[test]
    fn uboot_env_rewrite_fills_to_the_last_byte_and_no_further() {
        let before: [u8; 16] = env(0, &["a=1", "b=2"], 0);
        for (key, fits, too_long) in [(&b"a"[..], &b"1234"[..], &b"12345"[..]), (b"c", b"", b"1")] {
            let mut e = before;
            assert_eq!(set_rewrite(&mut e, key, too_long), Err(EnvError::NoSpace));
            assert!(e == before);
            set_rewrite(&mut e, key, fits).unwrap();
            assert_eq!(get(&e, key), Ok(Some(fits)));
            assert_eq!(get(&e, b"b"), Ok(Some(&b"2"[..])));
        }
    }

    /// As `fw_printenv` shows a robot's environment: the counters first, then a boot script of several sectors.
    const SCRIPT: &str = "bootcmd=test -n \"${BOOT_ORDER}\" || setenv BOOT_ORDER \"A\"; for BOOT_SLOT in \"${BOOT_ORDER}\"; do \
        if test \"x${BOOT_SLOT}\" = \"xA\"; then setexpr BOOT_A_LEFT ${BOOT_A_LEFT} - 1; setenv rauc_slot A; fi; done; saveenv; ";

    fn robot(a: &str, b: &str, order: &str) -> std::boxed::Box<[u8; ENV_BYTES]> {
        let script = std::format!("{}{}", SCRIPT, "run slot_boot; ".repeat(120));
        let partitions = std::format!("partitions={}", "name=boot,size=32M;".repeat(40));
        let mut out = std::boxed::Box::new([0u8; ENV_BYTES]);
        let entries = [a, b, order, "bootargs=root=PARTLABEL=rootfs_a rauc.slot=A", &script, "bootdelay=0", &partitions,
            "rauc_part=rootfs_a", "rauc_slot=A"].map(|e| if e.is_empty() { "unused=" } else { e });
        let mut at = ENTRIES_AT;
        for e in entries {
            out[at..at + e.len()].copy_from_slice(e.as_bytes());
            out[at + e.len()] = 0;
            at += e.len() + 1;
        }
        out[at] = 0;
        write_crc(&mut *out);
        out
    }

    /// The sectors in which two environments differ.
    fn diff(a: &[u8], b: &[u8]) -> u64 {
        a.chunks(SECTOR_LEN).zip(b.chunks(SECTOR_LEN)).enumerate().fold(0, |m, (i, (a, b))| m | u64::from(a != b) << i)
    }

    #[test]
    fn uboot_env_reads_the_boot_state() {
        let e = robot("BOOT_A_LEFT=0x0", "BOOT_B_LEFT=0x2", "BOOT_ORDER=A B");
        let state = BootState { order_has_a: true, order_has_b: true, boot_a_left: Some(0), boot_b_left: Some(2), rauc_slot: Some(BootSlot::A) };
        assert_eq!(UbootEnv::validate(&e), Ok(state));
        let empty = std::boxed::Box::new(env::<ENV_BYTES>(0, &[], 0));
        assert_eq!(UbootEnv::validate(&empty), Ok(BootState::default()));
        for (stored, left) in [("3", Ok(Some(3))), ("0x1F", Ok(Some(31))), ("010", Ok(Some(10))), ("0xffffffff", Ok(Some(u32::MAX))),
            ("0x100000000", Err(EnvError::NotACounter)), ("", Err(EnvError::NotACounter)), ("0x", Err(EnvError::NotACounter)),
            ("a", Err(EnvError::NotACounter)), ("-1", Err(EnvError::NotACounter)), ("+1", Err(EnvError::NotACounter))] {
            let e = robot(&std::format!("BOOT_A_LEFT={stored}"), "BOOT_B_LEFT=3", "BOOT_ORDER=B");
            assert_eq!(UbootEnv::validate(&e).map(|s| s.boot_a_left), left, "{stored}");
        }
    }

    #[test]
    fn uboot_env_gives_slot_a_one_attempt_or_none() {
        for (stored, left, after) in [("0x0", 1, "0x1"), ("0x1", 0, "0x0"), ("0", 1, "1"), ("1", 0, "0"), ("3", 1, "1"), ("0x1f", 1, "0x01"), ("12", 0, "00")] {
            let before = robot(&std::format!("BOOT_A_LEFT={stored}"), "BOOT_B_LEFT=0x2", "BOOT_ORDER=A B");
            let mut e = before.clone();
            let dirty = UbootEnv::set_boot_a_left(&mut e, left).unwrap();
            assert!(dirty.is_single_sector() && dirty.mask == diff(&*before, &*e));
            // all but the counter is as it was, so the whole is what a fresh writer makes
            assert!(e == robot(&std::format!("BOOT_A_LEFT={after}"), "BOOT_B_LEFT=0x2", "BOOT_ORDER=A B"));
            assert_eq!(UbootEnv::validate(&e).unwrap().boot_a_left, Some(left.into()));
            let once = e.clone();
            assert!(UbootEnv::set_boot_a_left(&mut e, left).unwrap().is_empty());
            assert!(e == once);
        }
    }

    #[test]
    fn uboot_env_never_gives_up_the_way_back_to_slot_b() {
        let (a, b, order) = ("BOOT_A_LEFT=0x1", "BOOT_B_LEFT=0x2", "BOOT_ORDER=A B");
        let good = robot(a, b, order);
        let mut flipped = good.clone();
        flipped[ENV_BYTES - 1] ^= 1;
        let mut unterminated = std::boxed::Box::new([b'x'; ENV_BYTES]);
        unterminated[ENTRIES_AT..ENTRIES_AT + 16].copy_from_slice(b"BOOT_A_LEFT=0x1\0");
        write_crc(&mut *unterminated);
        let cases = [
            (good.clone(), 2, EnvError::TooManyAttempts),
            (good, u8::MAX, EnvError::TooManyAttempts),
            (flipped, 0, EnvError::BadCrc),
            (unterminated, 0, EnvError::NoTerminator),
            (robot(a, b, "BOOT_ORDER=A"), 0, EnvError::OrderLacksSlot),
            (robot(a, b, "BOOT_ORDER=B"), 1, EnvError::OrderLacksSlot),
            (robot(a, b, "BOOT_ORDER=AB"), 1, EnvError::OrderLacksSlot),
            (robot(a, b, ""), 1, EnvError::OrderLacksSlot),
            (robot(a, "BOOT_B_LEFT=0", order), 1, EnvError::NoFallbackAttempts),
            (robot(a, "BOOT_B_LEFT=0x0", order), 0, EnvError::NoFallbackAttempts),
            (robot(a, "", order), 0, EnvError::NoFallbackAttempts),
            (robot(a, "BOOT_B_LEFT=x", order), 0, EnvError::NotACounter),
            (robot("", b, order), 1, EnvError::KeyNotFound),
        ];
        for (before, left, error) in cases {
            let mut e = before.clone();
            assert_eq!(UbootEnv::set_boot_a_left(&mut e, left), Err(error));
            assert!(e == before);
        }
    }

    #[test]
    fn uboot_env_names_exactly_the_sectors_it_changed() {
        // The value starts 17 bytes past the filler's length.
        for (filler, stored, left, mask) in [(492, "0x0", 1, 0b1), (493, "0x0", 1, 0b11), (494, "10", 0, 0b1), (494, "12", 0, 0b11),
            (495, "3", 1, 0b11), (1400, "0x1", 0, 0b101), (ENV_BYTES - 60, "0", 1, 1 << 63 | 1)] {
            let before = std::boxed::Box::new(env::<ENV_BYTES>(filler, &[&std::format!("BOOT_A_LEFT={stored}"), "BOOT_B_LEFT=3", "BOOT_ORDER=A B"], 0xff));
            let mut e = before.clone();
            assert_eq!(UbootEnv::set_boot_a_left(&mut e, left), Ok(DirtySectors { mask }), "{filler} {stored}");
            assert_eq!(diff(&*before, &*e), mask);
        }
    }
}
