//! The order Chromium gives a subresource's fields: the iteration order of its request header
//! map, an open-addressing table keyed by a hash of the lowercased UTF-16 name.

use crate::Headers;
use makepad_compact_str::CompactStr;

const SECRET: [u64; 3] = [0x2d35_8dcc_aa6c_78a5, 0x8bb8_4b93_962e_acc9, 0x4b33_a62e_d433_d4a3];

fn mix(a: u64, b: u64) -> u64 {
    let product = u128::from(a) * u128::from(b);
    product as u64 ^ (product >> 64) as u64
}

/// rapidhash of `key`, which is never empty.
fn rapidhash(key: &[u8]) -> u64 {
    let long = |at: usize| u64::from_le_bytes(key[at..at + 8].try_into().unwrap());
    let word = |at: usize| u64::from(u32::from_le_bytes(key[at..at + 4].try_into().unwrap()));
    let len = key.len();
    let mut seed = 0xbdd8_9aa9_8270_4029;
    seed ^= mix(seed ^ SECRET[0], SECRET[1]) ^ len as u64;
    let (a, b) = match len {
        0..4 => (u64::from(key[0]) << 56 | u64::from(key[len / 2]) << 32 | u64::from(key[len - 1]), 0),
        4..=16 => {
            let delta = (len & 24) >> (len >> 3);
            (word(0) << 32 | word(len - 4), word(delta) << 32 | word(len - 4 - delta))
        }
        _ => {
            let mut at = 0;
            if len > 48 {
                let (mut second, mut third) = (seed, seed);
                while len - at >= 48 {
                    seed = mix(long(at) ^ SECRET[0], long(at + 8) ^ seed);
                    second = mix(long(at + 16) ^ SECRET[1], long(at + 24) ^ second);
                    third = mix(long(at + 32) ^ SECRET[2], long(at + 40) ^ third);
                    at += 48;
                }
                seed ^= second ^ third;
            }
            if len - at > 16 {
                seed = mix(long(at) ^ SECRET[2], long(at + 8) ^ seed ^ SECRET[1]);
                if len - at > 32 {
                    seed = mix(long(at + 16) ^ SECRET[2], long(at + 24) ^ seed);
                }
            }
            (long(len - 16), long(len - 8))
        }
    };
    let product = u128::from(a ^ SECRET[1]) * u128::from(b ^ seed);
    mix(product as u64 ^ SECRET[0] ^ len as u64, (product >> 64) as u64 ^ SECRET[1])
}

type Slot = Option<(usize, (CompactStr, CompactStr))>;

/// Triangular probing in a power-of-two table. A repeated name joins the first one's value.
fn insert(slots: &mut [Slot], hash: usize, field: (CompactStr, CompactStr)) -> bool {
    let mask = slots.len() - 1;
    let mut at = hash & mask;
    for step in 1.. {
        match &mut slots[at] {
            Some((_, (name, value))) if name.eq_ignore_ascii_case(&field.0) => {
                value.push_str(", ");
                value.push_str(&field.1);
                return false;
            }
            Some(_) => at = (at + step) & mask,
            empty => {
                *empty = Some((hash, field));
                break;
            }
        }
    }
    true
}

/// `fields`, given in the order Chromium adds them, as its header map lists them.
pub(crate) fn map_order(fields: Headers) -> Headers {
    let mut slots: Vec<Slot> = vec![None; 8];
    let mut count = 0;
    for field in fields {
        let name: Vec<u8> = field.0.bytes().flat_map(|b| [b.to_ascii_lowercase(), 0]).collect();
        count += usize::from(insert(&mut slots, rapidhash(&name) as usize & 0xff_ffff, field));
        // The table stays at most half full.
        if count * 2 >= slots.len() {
            let mut grown = vec![None; slots.len() * 2];
            for (hash, field) in slots.into_iter().flatten() {
                insert(&mut grown, hash, field);
            }
            slots = grown;
        }
    }
    slots.into_iter().flatten().map(|(_, field)| field).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The map's order for `names`, added in this order.
    fn order(names: &str) -> String {
        let fields = names.split(' ').map(|name| (name.into(), CompactStr::new())).collect();
        map_order(fields).into_iter().map(|(name, _)| name).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn matches_the_orders_chrome_sends() {
        let hints = "sec-ch-ua-arch sec-ch-ua-platform device-memory sec-ch-ua-platform-version sec-ch-ua \
            sec-ch-device-memory sec-ch-ua-model sec-ch-ua-mobile sec-ch-ua-full-version-list sec-ch-ua-full-version \
            sec-ch-ua-bitness sec-ch-ua-wow64 sec-ch-prefers-color-scheme sec-ch-ua-form-factors User-Agent";
        let low = "sec-ch-ua-platform sec-ch-ua sec-ch-ua-mobile User-Agent";
        for (names, expected) in [
            (low.into(), "sec-ch-ua-platform User-Agent sec-ch-ua sec-ch-ua-mobile"),
            (format!("Content-Type {low}"), "sec-ch-ua-platform User-Agent sec-ch-ua Content-Type sec-ch-ua-mobile"),
            (format!("Authorization X-Token {low}"),
                "sec-ch-ua-platform Authorization User-Agent sec-ch-ua X-Token sec-ch-ua-mobile"),
            (format!("Accept X-Requested-With {low}"),
                "sec-ch-ua-platform X-Requested-With User-Agent Accept sec-ch-ua sec-ch-ua-mobile"),
            (format!("Content-Type {hints}"),
                "sec-ch-ua-full-version-list sec-ch-ua-platform device-memory sec-ch-ua sec-ch-ua-model sec-ch-ua-mobile \
                sec-ch-ua-form-factors sec-ch-ua-bitness sec-ch-ua-wow64 sec-ch-ua-arch sec-ch-ua-full-version Content-Type \
                sec-ch-device-memory sec-ch-prefers-color-scheme User-Agent sec-ch-ua-platform-version"),
            (format!("Origin {hints}"),
                "Origin sec-ch-ua-platform sec-ch-ua-full-version-list device-memory sec-ch-ua sec-ch-ua-model sec-ch-ua-mobile \
                sec-ch-ua-form-factors sec-ch-ua-bitness sec-ch-ua-wow64 sec-ch-ua-arch sec-ch-ua-full-version \
                sec-ch-device-memory sec-ch-prefers-color-scheme User-Agent sec-ch-ua-platform-version"),
        ] {
            assert_eq!(order(&names), expected);
        }
    }

    #[test]
    fn a_repeated_name_joins_the_first_value() {
        let fields = [("X-Token", "a"), ("x-token", "b")].map(|(k, v)| (k.into(), v.into()));
        assert_eq!(map_order(fields.into()), [("X-Token".into(), "a, b".into())]);
    }
}
