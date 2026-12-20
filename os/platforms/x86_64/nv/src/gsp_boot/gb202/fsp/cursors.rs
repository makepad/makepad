// SPDX-License-Identifier: MIT OR Apache-2.0
//! Passive GB202 FSP channel-zero observations (doc_id nvidia.gb202-gsp).
//! Kept independent of the driver so the boot diagnostic needs only core.
#![forbid(unsafe_code)]

pub const PAGE: u64 = 0x8f2000;

/// Aligned byte offsets within PAGE. EMEM control and data are excluded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum Cursor {
    CommandHead = 0xc00,
    CommandTail = 0xc04,
    ResponseHead = 0xc80,
    ResponseTail = 0xc84,
}

pub(super) fn valid_offset(word: u32) -> bool {
    word & !0xfffc == 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Empty {
    pub command: u32,
    pub response: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    Inaccessible(Cursor),
    Invalid(Cursor, u32),
    Reversed { queue: Cursor, head: u32, tail: u32 },
    Occupied { queue: Cursor, head: u32, tail: u32 },
    Changed { first: Empty, second: Empty },
}

/// At most two samples, with no waits, acknowledgement or retry. Equal
/// observations cannot establish ownership or rule out intervening traffic.
pub fn observe(mut read: impl FnMut(Cursor) -> u32) -> Result<Empty, Stop> {
    use Cursor::*;
    let mut word = |reg| match read(reg) {
        u32::MAX => Err(Stop::Inaccessible(reg)),
        value if !valid_offset(value) => Err(Stop::Invalid(reg, value)),
        value => Ok(value),
    };
    let mut pair = |queue, last| {
        let head = word(queue)?;
        let tail = word(last)?;
        if tail < head {
            Err(Stop::Reversed { queue, head, tail })
        } else if head != tail {
            Err(Stop::Occupied { queue, head, tail })
        } else {
            Ok(head)
        }
    };
    let mut sample = || -> Result<Empty, Stop> {
        Ok(Empty {
            command: pair(CommandHead, CommandTail)?,
            response: pair(ResponseHead, ResponseTail)?,
        })
    };
    let first = sample()?;
    let second = sample()?;
    if first != second { return Err(Stop::Changed { first, second }); }
    Ok(first)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Cursor::*;

    fn check(words: &[u32]) -> Result<Empty, Stop> {
        let mut i = 0;
        let result = observe(|reg| {
            assert_eq!(PAGE + reg as u64, [0x8f2c00, 0x8f2c04, 0x8f2c80, 0x8f2c84][i % 4]);
            i += 1;
            words[i - 1]
        });
        assert_eq!(i, words.len());
        result
    }

    #[test]
    fn requires_two_matching_empty_samples() {
        let first = Empty { command: 0, response: 0xfffc };
        assert_eq!(check(&[0, 0, 0xfffc, 0xfffc, 0, 0, 0xfffc, 0xfffc]), Ok(first));
        let second = Empty { command: 4, response: 8 };
        assert_eq!(check(&[0, 0, 0xfffc, 0xfffc, 4, 4, 8, 8]), Err(Stop::Changed { first, second }));
    }

    #[test]
    fn stops_at_first_unusable_word_or_pair() {
        assert_eq!(check(&[u32::MAX]), Err(Stop::Inaccessible(CommandHead)));
        assert_eq!(check(&[0, 2]), Err(Stop::Invalid(CommandTail, 2)));
        assert_eq!(check(&[0, 0, 0x10000]), Err(Stop::Invalid(ResponseHead, 0x10000)));
        assert_eq!(check(&[4, 0]), Err(Stop::Reversed { queue: CommandHead, head: 4, tail: 0 }));
        assert_eq!(check(&[0, 864]), Err(Stop::Occupied { queue: CommandHead, head: 0, tail: 864 }));
        assert_eq!(check(&[0, 0, 0, 0, 0, 0, 8, 24]), Err(Stop::Occupied { queue: ResponseHead, head: 8, tail: 24 }));
        assert_eq!(check(&[0, 0, 0, 0, 0, 0, 0, u32::MAX]), Err(Stop::Inaccessible(ResponseTail)));
    }
}
