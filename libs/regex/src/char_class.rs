use {
    super::{case_fold, range::Range},
    std::{cmp::Ordering, collections::BTreeMap, slice},
};

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct CharClass {
    bounds: Vec<u32>,
}

impl CharClass {
    pub(crate) fn heap_bytes(&self) -> usize {
        self.bounds.capacity() * size_of::<u32>()
    }

    pub fn any() -> Self {
        Self {
            bounds: vec![0, char::MAX as u32 + 1],
        }
    }

    pub fn contains(&self, c: char) -> bool {
        let c = c as u32;
        match self.bounds.binary_search_by(|&bound| {
            if bound < c {
                return Ordering::Less;
            }
            if bound > c {
                return Ordering::Greater;
            }
            Ordering::Equal
        }) {
            Ok(index) => index % 2 == 0,
            Err(index) => index % 2 == 1,
        }
    }

    pub fn iter(&self) -> Iter<'_> {
        Iter {
            iter: self.bounds.iter(),
        }
    }
}

impl<'a> IntoIterator for &'a CharClass {
    type Item = Range<char>;
    type IntoIter = Iter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[derive(Clone, Debug)]
pub struct Iter<'a> {
    iter: slice::Iter<'a, u32>,
}

impl<'a> Iterator for Iter<'a> {
    type Item = Range<char>;

    fn next(&mut self) -> Option<Self::Item> {
        Some(Range {
            start: char::from_u32(*self.iter.next()?).unwrap(),
            end: char::from_u32(*self.iter.next()? - 1).unwrap(),
        })
    }
}

#[derive(Debug)]
pub struct Builder {
    deltas: BTreeMap<u32, i32>,
}

impl Builder {
    pub fn new() -> Self {
        Self {
            deltas: BTreeMap::new(),
        }
    }

    pub fn add_ranges(&mut self, negated: bool, folded: bool, ranges: &[Range<char>]) {
        if negated {
            if folded {
                let mut builder = Builder::new();
                for &range in ranges {
                    builder.add_range(true, range);
                }
                let class = builder.build(true);
                for range in &class {
                    self.add_range_internal(Range::new(range.start as u32, range.end as u32));
                }
            } else {
                if ranges.is_empty() {
                    return;
                }
                let first_range_start = ranges.first().unwrap().start as u32;
                if first_range_start > 0 {
                    self.add_range_internal(Range::new(0, first_range_start - 1));
                }
                for window in ranges.windows(2) {
                    let previous_range_end = window[0].end as u32;
                    let next_range_start = window[1].start as u32;
                    assert!(previous_range_end + 1 < next_range_start);
                    self.add_range_internal(Range::new(
                        previous_range_end + 1,
                        next_range_start - 1,
                    ));
                }
                let last_range_end = ranges.last().unwrap().end as u32;
                if last_range_end < 0x10FFFF {
                    self.add_range_internal(Range::new(last_range_end + 1, 0x10FFFF));
                }
            }
        } else {
            for &range in ranges {
                self.add_range(folded, range);
            }
        }
    }

    pub fn add_range(&mut self, folded: bool, range: Range<char>) {
        if folded {
            case_fold::case_fold_range(range, |folded_range| {
                self.add_range_internal(Range::new(
                    folded_range.start as u32,
                    folded_range.end as u32,
                ))
            })
        } else {
            self.add_range_internal(Range::new(range.start as u32, range.end as u32))
        }
    }

    pub fn add_char(&mut self, folded: bool, c: char) {
        self.add_range(folded, Range::new(c, c));
    }

    pub fn build(&mut self, negated: bool) -> CharClass {
        let mut bounds = Vec::new();
        let mut count = 0;
        for (&bound, &delta) in &self.deltas {
            let next_count = count + delta;
            if (count == 0) != (next_count == 0) {
                bounds.push(bound);
            }
            count = next_count;
        }
        if negated {
            bounds = complement(&bounds);
        }
        self.deltas.clear();
        CharClass { bounds }
    }

    fn add_range_internal(&mut self, range: Range<u32>) {
        use std::collections::btree_map::Entry;

        for (start, end) in scalar_ranges(range.start, range.end + 1) {
            for (bound, delta) in [(start, 1), (end, -1)] {
                match self.deltas.entry(bound) {
                    Entry::Occupied(mut entry) => {
                        *entry.get_mut() += delta;
                        if *entry.get() == 0 {
                            entry.remove();
                        }
                    }
                    Entry::Vacant(entry) => {
                        entry.insert(delta);
                    }
                }
            }
        }
    }
}

/// The portions of a half-open interval below and above the surrogate block.
fn scalar_ranges(start: u32, end: u32) -> impl Iterator<Item = (u32, u32)> {
    [(start, end.min(0xD800)), (start.max(0xE000), end)]
        .into_iter()
        .filter(|(start, end)| start < end)
}

fn complement(bounds: &[u32]) -> Vec<u32> {
    let mut result = Vec::new();
    let mut add_gap = |from, to| {
        for (start, end) in scalar_ranges(from, to) {
            result.extend([start, end]);
        }
    };
    let mut gap_start = 0;
    for pair in bounds.chunks_exact(2) {
        add_gap(gap_start, pair[0]);
        gap_start = pair[1];
    }
    add_gap(gap_start, char::MAX as u32 + 1);
    result
}

#[cfg(test)]
mod tests {
    use super::{Builder, Range};
    use crate::parse;

    #[test]
    fn negated_classes_stay_scalar() {
        let cases: &[&[(char, char)]] = &[
            &[('\0', 'a'), ('\0', 'z')],
            &[('\0', '\u{FFFD}')],
            &[('\0', '\u{FF}')],
            &[('\u{E000}', '\u{E010}'), ('\u{E000}', '\u{F000}')],
            &[('\u{D7FF}', '\u{D7FF}')],
            &[('\u{E000}', '\u{E000}')],
            &[('\0', '\u{D7FF}')],
            &[('a', 'a')],
            &[('\0', char::MAX)],
        ];
        let probes = [
            '\0', 'a', 'b', 'z', '{', 'ÿ', 'Ā', '\u{D7FF}', '\u{E000}',
            '\u{FFFD}', '\u{FFFE}', char::MAX,
        ];
        let mut builder = Builder::new();
        for &ranges in cases {
            for &(start, end) in ranges {
                builder.add_range(false, Range::new(start, end));
            }
            let class = builder.build(true);
            for c in probes {
                let in_positive = ranges.iter().any(|&(start, end)| start <= c && c <= end);
                assert_eq!(class.contains(c), !in_positive, "complement of {ranges:?} at {c:?}");
            }
            for range in &class {
                assert!(range.start <= range.end, "ordered range in complement of {ranges:?}");
                assert!(range.end <= '\u{D7FF}' || range.start >= '\u{E000}',
                    "scalar interval in complement of {ranges:?}");
            }
        }

        // The gap between these table entries consists entirely of surrogates.
        builder.add_ranges(true, false, &[
            Range::new('\0', '\u{D7FF}'), Range::new('\u{E000}', char::MAX),
        ]);
        assert!(builder.build(false).bounds.is_empty());
        for pattern in ["[\u{80}-0]", "[^\u{80}-0]"] {
            assert!(parse::parse(pattern, Default::default(), &mut parse::Allocs::new()).is_err(),
                "descending range in {pattern:?}");
        }
    }
}
