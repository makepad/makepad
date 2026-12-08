//! Binary Unicode properties of strings (ECMA-262 §22.2.2.9, table 68): the
//! `v` flag's `\p{RGI_Emoji}` and its six parts. Unicode 17.0.0 emoji data
//! (`emoji-sequences.txt`, `emoji-zwj-sequences.txt`).
//!
//! The tables are streams of the base-32 varints `exec::numbers` reads:
//! - `BASIC`, `BASIC_VS`, `MODIFIER_BASE`: inversion lists of code points,
//!   as deltas between alternating starts and exclusive ends. `BASIC` holds
//!   the emoji that are one code point, `BASIC_VS` those written with a
//!   following U+FE0F, `MODIFIER_BASE` those that take a skin tone.
//! - `FLAGS`: the region codes, as deltas of `26 * first + second` letter.
//! - `ZWJ`: one template per sequence family: `2 * length + distinct`, then
//!   `length` symbols, where 0 is a skin tone slot and `n` is entry `n - 1`
//!   of `ZWJ_ALPHABET`. A family has every choice of tones for its slots;
//!   with `distinct`, two slots never take the same tone.

use super::exec::numbers;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StringProp { BasicEmoji, KeycapSequence, ModifierSequence, FlagSequence, TagSequence, ZwjSequence, RgiEmoji }

const VARIATION_SELECTOR: u32 = 0xFE0F;
const FIRST_MODIFIER: u32 = 0x1F3FB;
const REGIONAL_INDICATOR_A: u32 = 0x1F1E6;

fn ranges(data: &str) -> Vec<(u32, u32)> {
    let (mut out, mut at, mut iter) = (Vec::new(), 0, numbers(data));
    while let (Some(gap), Some(len)) = (iter.next(), iter.next()) {
        out.push((at + gap, at + gap + len - 1));
        at += gap + len;
    }
    out
}

fn code_points(data: &str) -> impl Iterator<Item = u32> {
    ranges(data).into_iter().flat_map(|(lo, hi)| lo..=hi)
}

/// Every sequence of the `ZWJ` templates.
fn zwj_sequences(out: &mut Vec<Vec<u32>>) {
    let alphabet: Vec<u32> = numbers(ZWJ_ALPHABET).collect();
    let mut iter = numbers(ZWJ);
    while let Some(head) = iter.next() {
        let template: Vec<u32> = (&mut iter).take(head as usize / 2).map(|s| if s == 0 { 0 } else { alphabet[s as usize - 1] }).collect();
        let slots = template.iter().filter(|&&c| c == 0).count() as u32;
        for choice in 0..5u32.pow(slots) {
            let tones = [choice % 5, choice / 5];
            if head & 1 == 1 && tones[0] == tones[1] {
                continue;
            }
            let mut slot = 0;
            out.push(template.iter().map(|&c| if c != 0 { c } else { slot += 1; FIRST_MODIFIER + tones[slot - 1] }).collect());
        }
    }
}

impl StringProp {
    pub(super) fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "Basic_Emoji" => Self::BasicEmoji,
            "Emoji_Keycap_Sequence" => Self::KeycapSequence,
            "RGI_Emoji_Modifier_Sequence" => Self::ModifierSequence,
            "RGI_Emoji_Flag_Sequence" => Self::FlagSequence,
            "RGI_Emoji_Tag_Sequence" => Self::TagSequence,
            "RGI_Emoji_ZWJ_Sequence" => Self::ZwjSequence,
            "RGI_Emoji" => Self::RgiEmoji,
            _ => return None,
        })
    }

    /// The property's one-code-point strings as sorted ranges, and its
    /// longer strings as code points. Decoded on every use: about 4 000
    /// short strings for `RGI_Emoji`, the union of the other six.
    pub(super) fn sets(self) -> (Vec<(u32, u32)>, Vec<Vec<u32>>) {
        let has = |part: Self| self == part || self == Self::RgiEmoji;
        let (mut singles, mut strings) = (Vec::new(), Vec::new());
        if has(Self::BasicEmoji) {
            singles = ranges(BASIC);
            strings.extend(code_points(BASIC_VS).map(|c| vec![c, VARIATION_SELECTOR]));
        }
        if has(Self::KeycapSequence) {
            strings.extend("#*0123456789".chars().map(|c| vec![u32::from(c), VARIATION_SELECTOR, 0x20E3]));
        }
        if has(Self::ModifierSequence) {
            strings.extend(code_points(MODIFIER_BASE).flat_map(|base| (0..5).map(move |tone| vec![base, FIRST_MODIFIER + tone])));
        }
        if has(Self::FlagSequence) {
            let mut code = 0;
            for delta in numbers(FLAGS) {
                code += delta;
                strings.push(vec![REGIONAL_INDICATOR_A + code / 26, REGIONAL_INDICATOR_A + code % 26]);
            }
        }
        if has(Self::TagSequence) {
            // The black flag, the subdivision in tag characters, the cancel tag.
            for subdivision in ["gbeng", "gbsct", "gbwls"] {
                let tags = subdivision.chars().map(|c| 0xE0000 + u32::from(c));
                strings.push(std::iter::once(0x1F3F4).chain(tags).chain([0xE007F]).collect());
            }
        }
        if has(Self::ZwjSequence) {
            zwj_sequences(&mut strings);
        }
        (singles, strings)
    }
}

const BASIC: &str = "64ICtGEDBCBpQCVCyBMrBBTBNBICRCFCIBFBVBHCBBEBCBHBECcBjBBBBEDBB9BDYBOB7aCzBBEBulxDBqGB+FBCKmDBYBUBCFBDVCuFhBMJBmCBWMrBEFMRDBDnCBBB7FC/BNEBYSBaCNB2C1CwBmCGBDDCEDELCHJjHMEB7IvBBKB5FwDNDLD5BBBEQCMEK";
const BASIC_VS: &str = "pFBEBt8HBMB4GBWB6CGPC9LBmFBdDBCFDnGBnHCKBJB6BCDFJBCBGBEBCBBCCBDBDCIDFBBBcCCBBCBBSBCBTBBEBBBCDBGBICWBGBBBBBVBGCCBCDIBFCCCBBCBBBBBGBDBRCPBCBbC8BByMCvODopBBMB5SBBB22vDCMCiEB0BBpHBCJJBmCBYCBDCCrBEFMTBBBBBnCBBB7FBrCCkBCCHNBCECBUBCBICJBFDMDIDCBBBEBGBDBGBwGBBDQGDBGBCB";
const MODIFIER_BASE: &str = "9wJB7GBQE3jzDB8BDCBCD1DCCLVEBODBEDBDHBBBYBpGCEBVBECuFDDFzCBQDJBLB/RBCBIIGBJKCD4BB9BCBCBBRDBNlHDqBJ";
const FLAGS: &str = "CBBBBCDBCCBBBBCBCBBCBBBBBBCBBBCBBBCBCBBCBCBBBCBBBBBBBDBBBBBFCDBCCLBCCCBKBBBOBBCCDJBCBBBBBDBBCBBBBBCCMCBECBIBBHBBBCBBBLICBPCBBEBCCFCBBBBGCHBBBBDCCBBBBBDBBBBBBBBBBBBBBBBCCBBCDDBCDFNOEBBBDBBBEBBDCCeKECCEBBBBCBBBBBBBBDBBCCBBBCBCBBCBBBBBDCCBDBGGBFGBBCCCCFHLNSUPHMK";
const ZWJ_ALPHABET: &str = "tgIvw/BgyJiyJoj9Dpj9Dxu+Dh9Jmj9Dnj9Dk7Jvt+D8t+D9t+Dj+8D219Duu+Drk9Dyu+D10J20Jo4J+58Dz78D878Dz88Dk98Do98Dr/8Dt/8D7l9D8l9Dnp9Dsp9Dg09Dy09Dwt+Dxt+Dyt+Dzt+D9o+D53Jk+8Dq+8Dr+8Ds+8Duj9Dvj9Dwj9Dxj9Dzj9D3j9Dhk9Dik9Dmk9Dnk9D1r9Dly9Dmy9Dny9Dry9Dty9Duy9Dj19D019D119Dmp+D1p+D3p+D4p+D5p+D8p+D9p+D+p+D4t+D5t+Dtu+Dvu+D0u+D2u+D3u+D4u+D5u+D6u+D7u+D8u+D9u+Dwh9Dv3+Dk88D+u+D/u+Dlp9Dz/8D74Kmh9Diy9Dwz+Dx3+Dy3+Dz2Jll9D5z+Dk68Dr/9Dr68Dp/9Dn1Jo48D0/8DgxJog9D1g9D6t+D7h9Dk6Jhi9Dov9Dux9Dol9D1x9Drl9D2x9Dr58D0sI1sI";
const ZWJ: &str = "MFBLCBFQFBLCBSBFGFBJKFBJBJGFBKKFBKBJKFBKBKKFBFBJOFBFBJBJKFBFBKOFBFBKBJOFBFBKBKKFBGBJOFBGBJBJKFBGBKOFBGBKBJOFBGBKBKQFABLCBFAUFABLCBSBFAPFAB4CBFAPFABpBBFAPFAB5CBFAMGBLCBFMGBLCBGQGBLCBSBFQGBLCBSBGGGBJKGBJBJGGBKKGBKBJKGBKBKKGBGBJOGBGBJBJKGBGBKOGBGBKBJOGBGBKBKQGABLCBFAQGABLCBGAUGABLCBSBFAUGABLCBSBGAPGAB4CBGAPGABpBBFAPGABpBBGAPGAB5CBGAKHBpBBHKHBHBTOHBHBTBTGHBTKHBTBTVHABLCBSBHARHABLCBHAOHABpBBHALjDABkDAIPBICKPABICIFBUCIFBVCIFBWCGFBXGFBYGFBZGFBaGFBbGFBcGFBdGFBeGFBfGFBgBGFBhBGFBiBGFBjBGFBkBGFBMMFBMBICGFBNMFBNBICGFBOMFBOBICKFABUCKFABVCKFABWCIFABXIFABYIFABZIFABaIFABbIFABcIFABdIFABeIFABfIFABgBIFABhBIFABiBIFABjBIFABkBIFABMOFABMBICIFABNOFABNBICIFABOOFABOBICIGBUCIGBVCIGBWCGGBXGGBYGGBZGGBaGGBbGGBcGGBdGGBeGGBfGGBgBGGBhBGGBiBGGBjBGGBkBGGBMMGBMBICGGBNMGBNBICGGBOMGBOBICKGABUCKGABVCKGABWCIGABXIGABYIGABZIGABaIGABbIGABcIGABdIGABeIGABfIGABgBIGABhBIGABiBIGABjBIGABkBIGABMOGABMBICIGABNOGABNBICIGABOOGABOBICIQBICKQABICIRBICKRABICIHBUCIHBVCIHBWCGHBXGHBYGHBZGHB6CGHBaGHBbGHBcGHBdGHBeGHBfGHBgBGHBhBGHBiBGHBjBGHBkBGHBMMHBMBICGHBNMHBNBICGHBOMHBOBICKHABUCKHABVCKHABWCIHABXIHABYIHABZIHAB6CIHABaIHABbIHABcIHABdIHABeIHABfIHABgBIHABhBIHABiBIHABjBIHABkBIHABMOHABMBICIHABNOHABNBICIHABOOHABOBICKqBABDCKqBABECKqBCBDCKqBCBECIPBDCOPBDCBICIPBECOPBECBICKPABDCQPABDCBICKPABECQPABECBICIrBBDCIrBBECKrBABDCKrBABECIsBBDCIsBBECKsBABDCKsBABECKtBABDCKtBABECKtBCBDCKtBCBECKuBABDCKuBABECKuBCBDCKuBCBECIvBBDCIvBBECKvBABDCKvBABECIwBBDCIwBBECKwBABDCKwBABECIxBBDCIxBBECKxBABDCKxBABECIyBBDCIyBBECKyBABDCKyBABECIzBBDCIzBBECKzBABDCKzBABECI0BBDCI0BBECK0BABDCK0BABECI1BBDCI1BBECK1BABDCK1BABECI2BBDCI2BBECK2BABDCK2BABECI3BBDCI3BBECK3BABDCK3BABECI4BBDCI4BBECK4BABDCK4BABECK5BABDCK5BABECK5BCBDCK5BCBECI6BBDCI6BBECK6BABDCK6BABECI7BBDCI7BBECK7BABDCK7BABECI8BBDCI8BBECK8BABDCK8BABECI9BBDCI9BBECK9BABDCK9BABECI+BBDCI+BBECK+BABDCK+BABECI/BBDCI/BBECK/BABDCK/BABECIgCBDCIgCBECKgCABDCKgCABECIhCBDCIhCBECKhCABDCKhCABECIiCBDCIiCBECKiCABDCKiCABECIQBDCOQBDCBICIQBECOQBECBICKQABDCQQABDCBICKQABECQQABECBICIjCBDCIjCBECKjCABDCKjCABECIkCBDCIkCBECKkCABDCKkCABECIlCBDCIlCBECKlCABDCKlCABECImCBDCImCBECKmCABDCKmCABECInCBDCInCBECKnCABDCKnCABECIoCBDCIoCBECKoCABDCKoCABECIpCBDCIpCBECKpCABDCKpCABECIqCBDCIqCBECKqCABDCKqCABECIrCBDCIrCBECKrCABDCKrCABECIsCBDCIsCBECKsCABDCKsCABECItCBDCItCBECKtCABDCKtCABECIRBDCORBDCBICIRBECORBECBICKRABDCQRABDCBICKRABECQRABECBICIuCBDCIuCBECKuCABDCKuCABECIvCBDCIvCBECKvCABDCKvCABECIwCBDCIwCBECKwCABDCKwCABECIxCBDCIxCBECKxCABDCKxCABECIyCBDCIyCBECKyCABDCKyCABECIzCBDCIzCBECKzCABDCKzCABECI0CBDCI0CBECK0CABDCK0CABECI1CBDCI1CBECK1CABDCK1CABECI2CBDCI2CBECK2CABDCK2CABECI3CBDCI3CBECK3CABDCK3CABECI7CBDCI7CBECI8CBDCI8CBECGFBlBGFBmBGFBnBGFBoBIFABlBIFABmBIFABnBIFABoBGGBlBGGBmBGGBnBGGBoBIGABlBIGABmBIGABnBIGABoBGHBlBGHBmBGHBnBGHBoBIHABlBIHABmBIHABnBIHABoBIlDCBmDILCB9CILCBnDGoDBpDGqDBrDK+CCBsDCI+CCBtDIuDBvDCGwDB/CGxDByDGgDB/CGgDB9CIzDB0DCK1DCB2DCG3DB4DG5DB6DI7DB8DCIhDB9DCIhDB+DCGHBiDPHAB4CBHAIHABiDPHAB5CBHA";

#[cfg(test)]
mod tests {
    use super::StringProp::{self, *};

    #[test]
    fn tables_decode_to_the_unicode_17_sets() {
        let count = |p: StringProp| {
            let (singles, strings) = p.sets();
            assert!(strings.iter().all(|s| s.len() > 1), "{p:?}: a one-code-point string belongs in the ranges");
            (singles.iter().map(|&(lo, hi)| hi - lo + 1).sum::<u32>() as usize, strings.len())
        };
        let parts = [BasicEmoji, KeycapSequence, ModifierSequence, FlagSequence, TagSequence, ZwjSequence].map(count);
        assert_eq!(parts, [(1193, 207), (0, 12), (0, 665), (0, 259), (0, 3), (0, 1614)]);
        assert_eq!(count(RgiEmoji), (1193, 2760), "RGI_Emoji is the union of its parts");
        let mut all = RgiEmoji.sets().1;
        all.sort();
        all.dedup();
        assert_eq!(all.len(), 2760, "no sequence is listed twice");
        // One of each kind: a keycap, a flag, a tone, a tag flag, a family with two tones.
        for s in [vec![0x23, 0xFE0F, 0x20E3], vec![0x1F1F3, 0x1F1F1], vec![0x1F44D, 0x1F3FD],
            vec![0x1F3F4, 0xE0067, 0xE0062, 0xE0073, 0xE0063, 0xE0074, 0xE007F],
            vec![0x1F9D1, 0x1F3FB, 0x200D, 0x1F91D, 0x200D, 0x1F9D1, 0x1F3FF]] {
            assert!(all.binary_search(&s).is_ok(), "{s:x?}");
        }
    }
}
