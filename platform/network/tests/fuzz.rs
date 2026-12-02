//! Fuzz targets for what a datagram or a pasted text reaches before anything is authenticated:
//! anyone on the network can send these bytes, not only a town member. Seeds are built here with
//! the crate's own writers; nothing is read from disk.
//!
//! - `stun`: the input is one datagram. `stun::parse`, `is_stun`, `check_integrity`,
//!   `check_fingerprint` and `reflect::answer` never panic. `reflect::read_answer(packet, tx)` is
//!   `Some` only for a binding success of method binding whose transaction id (header bytes
//!   8..20, after the type, the length and the magic cookie) is `tx`. A `reflect::Query` that
//!   asked two servers (transaction ids `TX` and `TX2`) takes the datagram from three sources:
//!   `handle` says `true` exactly when the source is a server that was asked, the datagram is
//!   STUN, and `read_answer` of it under that server's own transaction is `Some`; it then records
//!   that address for that server and nothing for the other, and the same datagram again is
//!   refused.
//! - `words`: the input is a bits selector, a separator selector and then two-byte tokens (a real
//!   word, a near miss, junk, a prefix). `words::decode` and `Invite::from_words` never panic. An
//!   `Ok` decode has `bits.div_ceil(8)` payload bytes with the unused low bits zero, names
//!   corrections only at positions that exist (increasing, one-based, at most the word count) with
//!   words of the list, and re-encodes to a text that decodes to the same payload with no
//!   correction. An error names positions that exist and at most three suggestions from the list.
//!   Separately, the rest of the input as a payload: `encode` joined as the UI joins it (plain,
//!   grouped with `group`, upper case, with commas) decodes to the payload with its low bits
//!   cleared.
//! - `seal_open`: the input is an aad length byte, the aad and the plaintext, which is cut into up
//!   to eight messages. Each message of one `Sealer` opens once with its plaintext, in any order,
//!   by the replay rule (a number opens if it is newer than the highest seen, or within the window
//!   below it and unseen); a refused one is `Replayed`. Any one flipped bit of the sealed bytes or
//!   the aad is `BadTag` and consumes nothing (the genuine message opens afterwards). Opened under
//!   other keys it is `BadTag`. The input itself as sealed bytes never opens.

use makepad_fuzz::{fnv1a64, Rng, Target};
use makepad_network::p2p::discover::Hint;
use makepad_network::p2p::reflect::{self, Query, Style};
use makepad_network::p2p::seal::{OpenError, Opener, SealKeys, Sealer};
use makepad_network::p2p::stun::{self, attr, Class};
use makepad_network::p2p::words::{self, Invite, BITS_PER_WORD, INVITE_DOMAIN, MIN_CHECK_BITS};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

// ---------------------------------------------------------------------------------------------
// stun

const TX: [u8; 12] = *b"txid-000-001";
const TX2: [u8; 12] = *b"txid-000-002";
const STUN_KEY: &[u8] = b"fuzz stun key";

fn server(n: u8) -> SocketAddr {
    SocketAddr::new(Ipv4Addr::new(198, 51, 100, n).into(), 3478)
}

fn run_stun(bytes: &[u8]) {
    let _ = stun::is_stun(bytes);
    let parsed = stun::parse(bytes);
    let _ = stun::check_integrity(bytes, STUN_KEY);
    let _ = stun::check_fingerprint(bytes);
    if let Some(answer) = reflect::answer(bytes, server(1)) {
        assert!(answer.len() <= bytes.len(), "a reflector answers no request with something bigger: {} for {}", answer.len(), bytes.len());
    }

    let mapped = reflect::read_answer(bytes, &TX);
    if mapped.is_some() {
        let message = parsed.as_ref().expect("an accepted answer parses");
        assert_eq!(&bytes[8..20], &TX, "an accepted answer carries our transaction id");
        assert_eq!(message.transaction, TX, "and parse reads the same transaction id");
        assert_eq!((message.class, message.method), (Class::Success, stun::BINDING), "and is a binding success");
    }

    // One fresh query per source: a datagram the first source took cannot be taken again.
    let servers = [server(1), server(2)];
    for from in [server(1), server(2), server(3)] {
        let mut ids = [TX, TX2].into_iter();
        let mut query = Query::new(&servers, Style::Padded, &mut |tx| tx.copy_from_slice(&ids.next().unwrap()), 0);
        let asked = query.poll(0);
        assert_eq!(asked.len(), 2, "both servers are asked at once");
        let expected = match from {
            f if f == server(1) => reflect::read_answer(bytes, &TX).filter(|_| stun::is_stun(bytes)),
            f if f == server(2) => reflect::read_answer(bytes, &TX2).filter(|_| stun::is_stun(bytes)),
            _ => None,
        };
        let took = query.handle(from, bytes);
        assert_eq!(took, expected.is_some(), "a query takes an answer for the transaction it asked that source, and nothing else (from {from})");
        let answers = query.result().answers;
        let one = answers.iter().find(|(addr, _)| *addr == server(1)).unwrap().1;
        let two = answers.iter().find(|(addr, _)| *addr == server(2)).unwrap().1;
        let want = (expected.filter(|_| from == server(1)), expected.filter(|_| from == server(2)));
        assert_eq!((one, two), want, "the taken answer is recorded for the server it came from only");
        assert!(!query.handle(from, bytes), "the same datagram is not taken twice");
    }
}

fn stun_seeds(seeds: &mut Vec<Vec<u8>>) {
    let v4 = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 7), 41394));
    let v6: SocketAddr = "[2001:db8::7]:41394".parse().unwrap();
    for tx in [TX, TX2] {
        seeds.push(reflect::request(&tx, Style::Padded));
        seeds.push(reflect::request(&tx, Style::Plain));
        seeds.push(stun::binding_success(&tx, v4, STUN_KEY));
        seeds.push(stun::binding_success(&tx, v6, STUN_KEY));
        seeds.push(stun::binding_request(&tx, "user:peer", "password", true));
        seeds.push(reflect::answer(&reflect::request(&tx, Style::Padded), v4).expect("a padded request is answered"));
        seeds.push(reflect::answer(&reflect::request(&tx, Style::Padded), v6).expect("a padded request is answered"));
    }
    // An answer without a FINGERPRINT, and a unit of every other attribute.
    let mut bare = stun::binding_success(&TX, v4, STUN_KEY);
    bare.truncate(20 + 12);
    bare[2..4].copy_from_slice(&12u16.to_be_bytes());
    seeds.push(bare);
    let mut all = reflect::request(&TX, Style::Plain);
    all.truncate(20);
    for kind in [attr::MAPPED_ADDRESS, attr::USERNAME, attr::ERROR_CODE, attr::PRIORITY, attr::USE_CANDIDATE, attr::SOFTWARE, attr::ICE_CONTROLLED, attr::ICE_CONTROLLING] {
        all.extend_from_slice(&kind.to_be_bytes());
        all.extend_from_slice(&5u16.to_be_bytes());
        all.extend_from_slice(&[1, 2, 3, 4, 5, 0, 0, 0]);
    }
    let length = (all.len() - 20) as u16;
    all[2..4].copy_from_slice(&length.to_be_bytes());
    seeds.push(all);
}

/// Half the inputs get a header length that matches the packet, so the attribute walk is reached.
fn stun_fixup(bytes: &mut Vec<u8>) {
    if bytes.len() >= 20 && fnv1a64(bytes) & 1 == 0 {
        let length = ((bytes.len() - 20) & !3) as u16;
        bytes.truncate(20 + length as usize);
        bytes[2..4].copy_from_slice(&length.to_be_bytes());
    }
}

const STUN_DICT: &[&[u8]] = &[
    &[0x21, 0x12, 0xa4, 0x42],
    &[0x01, 0x01],
    &[0x00, 0x01],
    &[0x00, 0x20, 0x00, 0x08, 0x00, 0x01],
    &[0x00, 0x20, 0x00, 0x14, 0x00, 0x02],
    &[0x80, 0x28, 0x00, 0x04],
    &[0x00, 0x08, 0x00, 0x14],
    &[0x00, 0x26],
];

static STUN: Target = Target { name: "stun", run: run_stun, seeds: stun_seeds, dict: STUN_DICT, fixup: Some(stun_fixup), max_len: 1300, smoke_execs: 1000, ..Target::BASE };
const STUN_REGRESS: &[(&str, &[u8])] = &[];

#[test]
fn fuzz_stun() {
    makepad_fuzz::run(&STUN, STUN_REGRESS)
}

// ---------------------------------------------------------------------------------------------
// words

const BITS: [usize; 16] = [0, 1, 7, 8, 11, 12, 33, 54, 64, 77, 105, 110, 147, 154, 3, 22];
const SEPARATORS: [&str; 8] = [" ", ",", "  ", " \u{b7} ", "-", "\n", ". ", "\u{a0}"];
const JUNK: [&str; 16] = [
    "", "\u{e9}", "\u{f1}and\u{fa}", "xyzzyxyzzy", "123", "\u{0}", "\u{fb01}sh", "a", "ab", "zzzz", "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    "\u{fc}n\u{ef}c\u{f6}d\u{e9}", "\u{1f600}", "WORD", "e\u{301}cho", "abcdefghijklmnop",
];

fn bits_of(selector: u8) -> usize {
    if selector < 16 {
        BITS[selector as usize]
    } else {
        selector as usize
    }
}

fn word_count(bits: usize) -> usize {
    bits / BITS_PER_WORD + (bits % BITS_PER_WORD + MIN_CHECK_BITS).div_ceil(BITS_PER_WORD)
}

/// The token text of the input's pairs.
fn words_text(bytes: &[u8]) -> String {
    let list = words::list();
    let separator = SEPARATORS[bytes.get(1).map_or(0, |b| (*b & 7) as usize)];
    let mut text = String::new();
    for (n, pair) in bytes.get(2..).unwrap_or(&[]).chunks(2).enumerate() {
        let (a, b) = (pair[0], pair.get(1).copied().unwrap_or(0));
        let word = list[(((a & 7) as usize) << 8 | b as usize) % list.len()];
        let token = match a >> 6 {
            0 => word.to_string(),
            1 => {
                // A near miss: one letter changed, dropped, added or swapped.
                let mut letters: Vec<char> = word.chars().collect();
                let at = b as usize % letters.len();
                match (a >> 3) & 3 {
                    0 => letters[at] = (b'a' + b % 26) as char,
                    1 => {
                        letters.remove(at);
                    }
                    2 => letters.insert(at, (b'a' + b % 26) as char),
                    _ => {
                        let other = (at + 1) % letters.len();
                        letters.swap(at, other);
                    }
                }
                letters.into_iter().collect()
            }
            2 => JUNK[b as usize % JUNK.len()].to_string(),
            _ => {
                let cut = 3 + b as usize % 3;
                let prefix = &word[..cut.min(word.len())];
                if a & 8 != 0 {
                    prefix.to_uppercase()
                } else {
                    prefix.to_string()
                }
            }
        };
        if n > 0 {
            text.push_str(separator);
        }
        text.push_str(&token);
    }
    text
}

fn check_error(error: &words::WordsError, expected: usize, got: usize) {
    match error {
        words::WordsError::Count { expected: e, got: g } => assert!(*g == got && *e != 0, "a count error names the words heard: {error:?} for {got}"),
        words::WordsError::Unknown { position, suggestions, .. } => {
            assert!((1..=got).contains(position) && *position <= expected, "an unknown word is at a position that exists: {error:?} of {got}");
            assert!(suggestions.len() <= 3 && suggestions.iter().all(|s| words::list().contains(s)), "at most three suggestions, all from the list: {error:?}");
        }
        _ => {}
    }
}

fn run_words(bytes: &[u8]) {
    let bits = bits_of(bytes.first().copied().unwrap_or(0));
    let text = words_text(bytes);
    let got = text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).count();
    let expected = word_count(bits);
    match words::decode(INVITE_DOMAIN, &text, bits) {
        Ok(decoded) => {
            assert_eq!(got, expected, "only the right count decodes");
            assert_eq!(decoded.payload.len(), bits.div_ceil(8), "the payload is the bits' bytes");
            if bits % 8 != 0 {
                assert_eq!(decoded.payload.last().unwrap() & (0xff >> (bits % 8)), 0, "the unused low bits are zero");
            }
            let mut last = 0;
            for correction in &decoded.corrected {
                assert!(correction.position > last && correction.position <= expected, "a correction names a position that exists, in order: {correction:?} of {expected}");
                assert!(words::list().contains(&correction.word), "a correction names a word of the list: {correction:?}");
                last = correction.position;
            }
            let joined = words::encode(INVITE_DOMAIN, &decoded.payload, bits).join(" ");
            let again = words::decode(INVITE_DOMAIN, &joined, bits).expect("the encoding of a decoded payload decodes");
            assert_eq!((again.payload, again.corrected.len()), (decoded.payload, 0), "decode of encode is the payload, with no correction");
        }
        Err(error) => check_error(&error, expected, got),
    }

    match Invite::from_words(&text) {
        Ok((invite, corrected)) => {
            assert!(corrected.iter().all(|c| (1..=14).contains(&c.position)), "an invite's correction is at a position that exists: {corrected:?}");
            let joined = invite.to_words().join(" ");
            assert_eq!(Invite::from_words(&joined), Ok((invite, Vec::new())), "an invite read from words writes back to the same invite");
        }
        Err(error) => check_error(&error, got, got),
    }

    // The rest of the input as a payload, written as the UI writes and read as the UI reads.
    let payload = bytes.get(2..).unwrap_or(&[]);
    if !payload.is_empty() {
        let cut = (bytes[0] as usize) % 8;
        let bits = payload.len() * 8 - cut.min(payload.len() * 8 - 1);
        let list = words::encode(INVITE_DOMAIN, payload, bits);
        let mut wanted = payload[..bits.div_ceil(8)].to_vec();
        if bits % 8 != 0 {
            *wanted.last_mut().unwrap() &= 0xff << (8 - bits % 8);
        }
        let plain = list.join(" ");
        let grouped = words::group(&list);
        let upper = plain.to_uppercase();
        let commas = list.join(", ");
        for (form, text) in [("plain", plain), ("grouped", grouped), ("upper case", upper), ("commas", commas)] {
            let decoded = words::decode(INVITE_DOMAIN, &text, bits).unwrap_or_else(|e| panic!("{form}: the words of encode decode: {e:?}"));
            assert_eq!((&decoded.payload, decoded.corrected.len()), (&wanted, 0), "{form}: decode is encode's inverse, with the low bits cleared");
        }
    }
}

fn words_pairs(out: &mut Vec<u8>, list: &[&str]) {
    let all = words::list();
    for word in list {
        let index = all.iter().position(|w| w == word).unwrap();
        out.push((index >> 8) as u8 & 7);
        out.push(index as u8);
    }
}

fn words_seeds(seeds: &mut Vec<Vec<u8>>) {
    // Real invites: ten words, and fourteen with a local address.
    let addr = SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 23), 41394);
    // An invite's local address is RFC 1918; written as a number, as words.rs's own tests do.
    let lan = SocketAddrV4::new(Ipv4Addr::from(0x0a00_0014u32), 51820);
    for (nat, lan) in [(Hint::Easy, None), (Hint::Symmetric, Some(lan))] {
        let invite = Invite { nat, addr, lan, commit: 0x33_8a4f_7910_99dd };
        let mut seed = vec![if lan.is_some() { 13 } else { 10 }, 0];
        words_pairs(&mut seed, &invite.to_words());
        seeds.push(seed);
    }
    for (selector, payload) in [(3u8, &[0xa5u8][..]), (14, &[1, 2, 3][..]), (7, &[9, 8, 7, 6, 5, 4, 3][..])] {
        let bits = bits_of(selector);
        let mut seed = vec![selector, 2];
        let words = words::encode(INVITE_DOMAIN, payload, bits.min(payload.len() * 8));
        words_pairs(&mut seed, &words);
        seeds.push(seed);
    }
    // A near miss, a prefix, junk and a long run of one word.
    seeds.push(vec![0, 0, 0x40, 3, 0xc0, 4, 0x80, 2, 0x88, 5]);
    seeds.push([vec![12, 1], (0..14).flat_map(|n| [0u8, n]).collect()].concat());
}

static WORDS: Target = Target { name: "words", run: run_words, seeds: words_seeds, max_len: 80, smoke_execs: 1000, ..Target::BASE };
const WORDS_REGRESS: &[(&str, &[u8])] = &[];

#[test]
fn fuzz_words() {
    makepad_fuzz::run(&WORDS, WORDS_REGRESS)
}

// ---------------------------------------------------------------------------------------------
// seal_open

const MESSAGES: usize = 8;

fn keys(ikm: u8) -> SealKeys {
    SealKeys::derive(&[ikm; 32], b"fuzz salt", &[b"fuzz seal"]).expect("derive keys")
}

fn run_seal(bytes: &[u8]) {
    let aad_len = (bytes.first().copied().unwrap_or(0) as usize).min(bytes.len().saturating_sub(1));
    let aad = bytes.get(1..1 + aad_len).unwrap_or(&[]);
    let plain = bytes.get(1 + aad_len..).unwrap_or(&[]);
    let width = 1 + fnv1a64(bytes) as usize % 6;

    // The input as sealed bytes never opens.
    let mut out = Vec::new();
    let mut stranger = Opener::new(keys(1), width);
    assert!(stranger.open(aad, bytes, &mut out).is_err() && out.is_empty(), "random bytes never open");
    assert!(stranger.verify(aad, bytes).is_err(), "nor verify");

    let mut sealer = Sealer::new(keys(1));
    let chunk = plain.len().div_ceil(MESSAGES).max(1);
    let pieces: Vec<&[u8]> = if plain.is_empty() { vec![&[][..]] } else { plain.chunks(chunk).collect() };
    let sealed: Vec<Vec<u8>> = pieces
        .iter()
        .enumerate()
        .map(|(n, piece)| {
            let mut sealed = Vec::new();
            assert_eq!(sealer.seal(aad, piece, &mut sealed).unwrap(), n as u64, "sequence numbers count from zero");
            assert_eq!(sealed.len(), 6 + piece.len() + 16, "a sealed message is the sequence, the ciphertext and the tag");
            sealed
        })
        .collect();

    let mut rng = Rng::new(fnv1a64(bytes));
    let mut opener = Opener::new(keys(1), width);
    let mut other = Opener::new(keys(2), width);
    let (mut highest, mut seen) = (0u64, Vec::<u64>::new());
    let mut order: Vec<usize> = (0..sealed.len()).collect();
    for i in (1..order.len()).rev() {
        order.swap(i, rng.below(i + 1));
    }
    // Take some messages twice, to meet the refusals.
    let repeats = order.clone().into_iter().filter(|_| rng.one_in(3)).collect::<Vec<_>>();
    order.extend(repeats);
    for n in order {
        let seq = n as u64;
        let message = &sealed[n];
        assert_eq!(other.open(aad, message, &mut out), Err(OpenError::BadTag), "another pairing's keys never open it");
        // One flipped bit, anywhere, is a bad tag, and consumes nothing.
        let bit = rng.below(message.len() * 8);
        let mut flipped = message.clone();
        flipped[bit / 8] ^= 1 << (bit % 8);
        assert_eq!(opener.open(aad, &flipped, &mut out), Err(OpenError::BadTag), "bit {bit} of the sealed bytes flipped");
        assert_eq!(opener.verify(aad, &flipped), Err(OpenError::BadTag), "verify refuses it too");
        if !aad.is_empty() {
            let bit = rng.below(aad.len() * 8);
            let mut flipped = aad.to_vec();
            flipped[bit / 8] ^= 1 << (bit % 8);
            assert_eq!(opener.open(&flipped, message, &mut out), Err(OpenError::BadTag), "bit {bit} of the aad flipped");
        }
        // The replay rule: newer than the highest seen, or within the window below it and unseen.
        let fresh = seq > highest || (highest - seq < width as u64 && !seen.contains(&seq));
        match opener.open(aad, message, &mut out) {
            Ok(got) => {
                assert!(fresh, "message {seq} opened although it was seen or older than the window ({width}) below {highest}");
                assert_eq!((got, &out[..]), (seq, pieces[n]), "it opens to its sequence and plaintext");
                highest = highest.max(seq);
                seen.push(seq);
            }
            Err(error) => {
                assert!(!fresh, "message {seq} is fresh (highest {highest}, window {width}) but was refused: {error:?}");
                assert_eq!((error, out.is_empty()), (OpenError::Replayed, true), "a replay is refused with nothing written");
            }
        }
    }
}

fn seal_seeds(seeds: &mut Vec<Vec<u8>>) {
    seeds.push(vec![0]);
    seeds.push(vec![4, b'a', b'a', b'd', b'1', 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
    seeds.push([vec![0], (0..100u8).collect()].concat());
    // A sealed message itself.
    let mut sealed = Vec::new();
    Sealer::new(keys(1)).seal(b"aad", b"plaintext", &mut sealed).unwrap();
    seeds.push([vec![3], b"aad".to_vec(), sealed].concat());
}

static SEAL: Target = Target { name: "seal_open", run: run_seal, seeds: seal_seeds, max_len: 400, smoke_execs: 600, ..Target::BASE };
const SEAL_REGRESS: &[(&str, &[u8])] = &[];

#[test]
fn fuzz_seal_open() {
    makepad_fuzz::run(&SEAL, SEAL_REGRESS)
}
