#![forbid(unsafe_code)]

//! Compression dictionary transport (RFC 9842): a stored response that a site offers as a
//! dictionary (`Use-As-Dictionary`), and the `dcb` and `dcz` bodies compressed against one.

use crate::decode::{decode_body, zstd_frames};
use crate::http_cache::Stored;
use crate::structured::{dictionary, Item, Member};
use crate::url_pattern::UrlPattern;
use crate::origin::StorageKey;
use crate::{shared_brotli, Headers, NetError, RequestDestination, Url};
use makepad_network::digest::{base64_encode, sha256_hash};
use std::sync::Arc;

/// Longer ones are refused (RFC 9842 §2.1.3).
const MAX_ID_CHARS: usize = 1024;

/// What `Use-As-Dictionary` says about the stored response that carries it.
pub(crate) struct Dictionary {
    /// The top-level site and origin whose documents may use it.
    pub partition: StorageKey,
    pattern: UrlPattern,
    pattern_len: usize,
    /// The destinations it is for; empty for any.
    destinations: Vec<String>,
    id: String,
    hash: [u8; 32],
}

impl Dictionary {
    /// The dictionary that the response to `url` offers, `body` being its content with every
    /// coding undone.
    pub(crate) fn new(headers: &Headers, url: &Url, partition: &StorageKey, body: impl FnOnce() -> Option<Vec<u8>>) -> Option<Self> {
        let (mut pattern, mut destinations, mut id) = (None, Vec::new(), String::new());
        for (key, value) in dictionary(headers, "use-as-dictionary")? {
            match (key.as_str(), value) {
                ("match", Member::Item(Item::String(text))) => pattern = Some(text),
                ("match-dest", value) => destinations = value.strings()?,
                ("id", Member::Item(Item::String(text))) if text.len() <= MAX_ID_CHARS => id = text,
                ("type", Member::Item(Item::Token(kind))) if kind == "raw" => {}
                ("match" | "id" | "type", _) => return None,
                _ => {}
            }
        }
        let text = pattern?;
        Some(Self {
            partition: partition.clone(), pattern: UrlPattern::new(&text, url)?, pattern_len: text.len(), destinations, id,
            hash: sha256_hash(&body()?),
        })
    }

    /// How well it fits a request for `url` (RFC 9842 §2.2.3): naming the destination counts
    /// before a longer pattern.
    pub(crate) fn fits(&self, url: &Url, destination: RequestDestination) -> Option<(bool, usize)> {
        let destination = match destination {
            RequestDestination::Empty => "",
            other => other.as_str(),
        };
        let fits = (self.destinations.is_empty() || self.destinations.iter().any(|d| d == destination)) && self.pattern.matches(url);
        fits.then_some((!self.destinations.is_empty(), self.pattern_len))
    }

    pub(crate) fn offer(&self, stored: &Stored) -> Offer {
        Offer { id: self.id.clone(), hash: self.hash, coding: stored.coding(), body: stored.body.clone() }
    }
}

/// The dictionary one request offers the server.
pub(crate) struct Offer {
    id: String,
    hash: [u8; 32],
    /// The coding `body` still has.
    coding: String,
    body: Arc<[u8]>,
}

impl Offer {
    /// Names the dictionary in a request, where Chromium's network stack does: after every field
    /// but `Priority`. `false` when the request takes no coded body.
    pub(crate) fn add_to(&self, headers: &mut Headers) -> bool {
        let Some((_, accepted)) = headers.iter_mut().find(|(k, v)| k.eq_ignore_ascii_case("accept-encoding") && v != "identity") else {
            return false;
        };
        accepted.push_str(", dcb, dcz");
        let id = self.id.replace('\\', "\\\\").replace('"', "\\\"");
        let fields = [("available-dictionary", format!(":{}:", base64_encode(&self.hash))), ("dictionary-id", format!("\"{id}\""))];
        let at = headers.iter().rposition(|(k, _)| !k.eq_ignore_ascii_case("priority")).map_or(0, |last| last + 1);
        headers.splice(at..at, fields.into_iter().take(if id.is_empty() { 1 } else { 2 }).map(|(k, v)| (k.into(), v.into())));
        true
    }

    /// The dictionary, when `named` is its hash.
    fn bytes(&self, named: &[u8], limit: usize) -> Result<Vec<u8>, NetError> {
        if named != self.hash {
            return Err(NetError::InvalidEncoding);
        }
        decode_body(self.body.to_vec(), &self.coding, limit)
    }
}

/// The prefix of a body coded `dcb` (RFC 9842 §4.1) or `dcz` (§4.2), before the dictionary's hash.
const DCB_MAGIC: &[u8] = b"\xffDCB";
const DCZ_MAGIC: &[u8] = b"\x5e\x2a\x4d\x18\x20\0\0\0";

/// Undoes a `dcb` or `dcz` coding with the dictionary the request offered.
pub(crate) fn decompress(body: &[u8], zstd: bool, offer: &Offer, limit: usize) -> Result<Vec<u8>, NetError> {
    let magic = if zstd { DCZ_MAGIC } else { DCB_MAGIC };
    let (hash, data) = body.strip_prefix(magic).and_then(|rest| rest.split_at_checked(32)).ok_or(NetError::InvalidEncoding)?;
    let dictionary = offer.bytes(hash, limit)?;
    if zstd { decode_zstd(data, &dictionary, limit) } else { shared_brotli::decode(data, &dictionary, limit) }
}

/// Encodes the smallest Zstandard window descriptor (RFC 8878 §3.1.1.1.2) covering `need` bytes.
fn zstd_window_descriptor(need: u64) -> u8 {
    for exp in 0u8..=31 {
        let base = 1u64 << (10 + u32::from(exp));
        for mant in 0u8..8 {
            if base + (base >> 3) * u64::from(mant) >= need {
                return (exp << 3) | mant;
            }
        }
    }
    0xff
}

/// Decodes a single `dcz` frame (RFC 9842 §4.2) behind raw blocks holding the dictionary.
fn decode_zstd(data: &[u8], dictionary: &[u8], limit: usize) -> Result<Vec<u8>, NetError> {
    // RFC 9842 §4.2: a window of 8 MiB or 1.25 times the dictionary, but never over 128 MiB.
    let window = (dictionary.len() as u64 / 4 * 5).clamp(8 << 20, 128 << 20);
    let frames = zstd_frames(data, window)?;
    if frames.len() != 1 {
        return Err(NetError::InvalidEncoding);
    }
    let frame = &frames[0];
    if frame.header.dictionary_id != 0 {
        return Err(NetError::InvalidEncoding);
    }
    // Single-segment frames may declare a window smaller than the prefix dictionary; enforce
    // the frame's window (at least dictionary length, never above the RFC 9842 window cap).
    let needed_window = frame.header.window_size.max(dictionary.len() as u64).min(window);
    let mut joined = Vec::with_capacity(6 + dictionary.len() + (dictionary.len() >> 17) * 3 + 3 + frame.blocks.len());
    joined.extend_from_slice(&[0x28, 0xb5, 0x2f, 0xfd, 0x00, zstd_window_descriptor(needed_window)]);
    for block in dictionary.chunks(128 << 10) {
        joined.extend_from_slice(&((block.len() as u32) << 3).to_le_bytes()[..3]);
        joined.extend_from_slice(block);
    }
    joined.extend_from_slice(frame.blocks);
    let whole = makepad_zstd_decode::decode(&joined, dictionary.len().saturating_add(limit)).map_err(crate::decode::zstd_error)?;
    let content = whole.get(dictionary.len()..).ok_or(NetError::InvalidEncoding)?;
    let checksum = frame.checksum.is_none_or(|sum| sum == makepad_zstd_decode::xxh64(content, 0) as u32);
    if !checksum || frame.header.content_size.is_some_and(|size| size != content.len() as u64) {
        return Err(NetError::InvalidEncoding);
    }
    Ok(content.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::*;

    const TEXT: &[u8] = b"This is a test dictionary.\n";
    const SITE: &str = "https://site.test/app/";

    fn url(path: &str) -> Url {
        Url::parse_with_base(path, &Url::parse(SITE).unwrap()).unwrap()
    }

    fn respond(client: &mut FetchClient<MockTransport>, path: &str, fields: &[(&str, &str)], body: &[u8]) {
        let mut response = RawHttpResponse::new(200, body);
        response.headers = fields.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect();
        client.transport.insert("GET", &url(path), response);
    }

    /// A client for which `/app/dict` is a stored dictionary with the given header fields.
    fn client(fields: &[(&str, &str)]) -> FetchClient<MockTransport> {
        let mut client = FetchClient::new(MockTransport::default());
        client.profile = ClientProfile::chromium_macos(CHROMIUM_MAJOR_VERSION);
        respond(&mut client, "dict", fields, TEXT);
        respond(&mut client, "data", &[], b"plain");
        client.fetch(FetchRequest::cors(url("dict"), url("").origin())).unwrap();
        client
    }

    /// The dictionary fields the last request had, and its `Accept-Encoding`.
    fn offered(client: &FetchClient<MockTransport>) -> (Option<String>, Option<String>, String) {
        let last = client.transport.requests().pop().unwrap();
        let field = |name: &str| last.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.to_string());
        (field("available-dictionary"), field("dictionary-id"), field("accept-encoding").unwrap())
    }

    const FRESH: (&str, &str) = ("Cache-Control", "max-age=3600");
    const HASH: &str = ":U5abz16WDg7b8KS93msLPpOB4Vbef1uRzoORYkJw9BY=:";

    #[test]
    fn stored_dictionaries_are_offered_to_matching_requests() {
        for (fields, id) in [
            (vec![("Use-As-Dictionary", r#"match="/app/*", id="a\"b\\", type=raw, extra=1"#), FRESH], Some(Some(r#""a\"b\\""#))),
            (vec![("Use-As-Dictionary", r#"match="d*", match-dest=("" "image")"#), FRESH], Some(None)),
            (vec![("Use-As-Dictionary", r#"match="/app/*", match-dest=()"#), ("Cache-Control", "max-age=0, stale-while-revalidate=60")], Some(None)),
            (vec![("Use-As-Dictionary", r#"match="/app/*", match-dest=("image")"#), FRESH], None),
            (vec![("Use-As-Dictionary", r#"match="/other/*""#), FRESH], None),
            (vec![("Use-As-Dictionary", r#"match="https://cdn.test/*""#), FRESH], None),
            (vec![("Use-As-Dictionary", r#"match="/(.*)""#), FRESH], None),
            (vec![("Use-As-Dictionary", r#"match="/app/*", type=other"#), FRESH], None),
            (vec![("Use-As-Dictionary", r#"match=/app/*"#), FRESH], None),
            (vec![("Use-As-Dictionary", r#"match="/app/*""#), ("Cache-Control", "max-age=60, no-cache"), ("ETag", "\"1\"")], None),
            (vec![("Use-As-Dictionary", r#"match="/app/*""#), FRESH, ("Age", "7200"), ("ETag", "\"1\"")], None),
        ] {
            let mut client = client(&fields);
            client.fetch(FetchRequest::cors(url("data"), url("").origin())).unwrap();
            let expected = match id {
                Some(id) => (Some(HASH.into()), id.map(str::to_owned), "gzip, deflate, br, zstd, dcb, dcz".into()),
                None => (None, None, "gzip, deflate, br, zstd".to_owned()),
            };
            assert_eq!(offered(&client), expected, "{fields:?}");
        }
    }

    #[test]
    fn dictionaries_stay_with_their_document_and_credentials() {
        let dictionary = [("Use-As-Dictionary", r#"match="/app/*""#), FRESH, ("Access-Control-Allow-Origin", "*")];
        let mut client = client(&dictionary);
        let last_offer = |client: &FetchClient<MockTransport>| offered(client).0;
        client.fetch(FetchRequest { credentials: CredentialsMode::Omit, ..FetchRequest::cors(url("data"), url("").origin()) }).unwrap();
        assert_eq!(last_offer(&client), None, "without credentials");
        client.fetch(FetchRequest::no_cors(url("data"), url("").origin())).unwrap();
        assert_eq!(last_offer(&client).as_deref(), Some(HASH), "same-origin subresource");
        client.fetch(FetchRequest::get(url("data"))).unwrap();
        assert_eq!(last_offer(&client).as_deref(), Some(HASH), "navigation to the dictionary's origin");
        let mut ranged = FetchRequest::cors(url("data"), url("").origin());
        ranged.headers.push(("Range".into(), "bytes=0-1".into()));
        client.fetch(ranged).unwrap();
        assert_eq!(offered(&client), (None, None, "identity".into()), "a range");

        let other = Url::parse("https://other.test/").unwrap().origin();
        crate::fetch::with_top_level_site(Some(other.clone()), || client.fetch(FetchRequest::cors(url("data"), url("").origin()))).unwrap();
        assert_eq!(last_offer(&client), None, "another top-level site");
        let anonymous = |path| FetchRequest { mode: RequestMode::Cors, ..FetchRequest::no_cors(url(path), other.clone()) };
        respond(&mut client, "data", &[("Access-Control-Allow-Origin", "*")], b"plain");
        client.fetch(anonymous("data")).unwrap();
        assert_eq!(last_offer(&client), None, "another origin's document");
        client.fetch(FetchRequest::no_cors(url("dict"), other.clone())).unwrap();
        client.fetch(anonymous("data")).unwrap();
        assert_eq!(last_offer(&client), None, "an opaque response registers nothing");
        client.clear_cache();
        client.fetch(anonymous("dict")).unwrap();
        client.fetch(anonymous("data")).unwrap();
        assert_eq!(last_offer(&client).as_deref(), Some(HASH), "its own dictionary");
        client.fetch(FetchRequest::no_cors(url("data"), other)).unwrap();
        assert_eq!(last_offer(&client), None, "an opaque load");
    }

    #[test]
    fn the_best_dictionary_names_the_destination_then_has_the_longest_pattern() {
        let mut client = client(&[FRESH]);
        let origin = url("").origin();
        for (path, pattern) in [("a", r#"match="/app/da*""#), ("b", r#"match="/app/*", match-dest=("")"#), ("c", r#"match="/app/d*", match-dest=("")"#)] {
            respond(&mut client, path, &[("Use-As-Dictionary", &format!("{pattern}, id=\"{path}\"")), FRESH], path.as_bytes());
        }
        for (path, best) in [("a", "a"), ("b", "b"), ("c", "c")] {
            client.fetch(FetchRequest::cors(url(path), origin.clone())).unwrap();
            client.fetch(FetchRequest::cors(url("data"), origin.clone())).unwrap();
            assert_eq!(offered(&client).1, Some(format!("\"{best}\"")));
        }
        respond(&mut client, "newer", &[("Use-As-Dictionary", r#"match="/app/*a", match-dest=(""), id="n""#), FRESH], b"n");
        client.fetch(FetchRequest::cors(url("newer"), origin.clone())).unwrap();
        client.fetch(FetchRequest::cors(url("data"), origin)).unwrap();
        assert_eq!(offered(&client).1.as_deref(), Some("\"n\""), "the most recent of equals");
    }

    #[test]
    fn coded_bodies_decode_once_and_are_stored_decoded() {
        // Streams of the web platform tests, made with the `brotli` and `zstd` tools.
        let streams = [
            ("dcb", b"\xffDCB".as_slice(), "a198018062a44c1ddf12848caec2ca6022076e810514c9b7c3448ebc16e0150eecc1ee34333e0d"),
            ("dcz", b"\x5e\x2a\x4d\x18\x20\0\0\0", "28b52ffd2434f5000098636f6d70726573736564617461207573696e67030059f97354462726109e99f2bc"),
        ];
        for (coding, magic, stream) in streams {
            let stream: Vec<u8> = stream.as_bytes().chunks(2)
                .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap()).collect();
            let body = [magic, &sha256_hash(TEXT), &stream].concat();
            let length = body.len().to_string();
            let fields = [("Content-Encoding", coding), ("Content-Length", &length), FRESH, ("Vary", "Accept-Encoding, Available-Dictionary")];
            let dictionary = [("Use-As-Dictionary", r#"match="/app/data*""#), FRESH];
            let request = || FetchRequest::cors(url("data"), url("").origin());
            let mut client = client(&dictionary);
            respond(&mut client, "data", &fields, &body);
            for _ in 0..2 {
                let response = client.fetch(request()).unwrap();
                assert_eq!(response.body, b"This is compressed test data using a test dictionary");
                assert_eq!(response.header("content-encoding"), Some(coding));
            }
            assert_eq!(client.transport.requests().len(), 2, "the second answer is the stored one");

            // Another dictionary's hash, or none offered: the head arrives, the body fails.
            let mut mismatched = body.clone();
            mismatched[magic.len()] ^= 1;
            let mut damaged = body;
            *damaged.last_mut().unwrap() ^= 1;
            for (offers, body) in [(true, &mismatched), (true, &damaged), (false, &mismatched)] {
                let mut client = self::client(if offers { &dictionary } else { &[] });
                respond(&mut client, "data", &fields, body);
                for _ in 0..2 {
                    assert!(matches!(client.fetch(request()), Err(NetError::BrokenBody(head, _)) if head.status == 200));
                }
                assert_eq!(client.transport.requests().len(), 3, "nothing broken is stored");
            }
        }
    }

    #[test]
    fn clear_site_data_drops_dictionaries_cookies_and_responses() {
        for (value, offers, cookie, reloads) in [
            ("\"storage\"", true, true, false), ("\"cookies\"", false, false, false),
            ("\"storage\", \"cache\"", false, true, true), ("\"*\"", false, false, true),
        ] {
            let mut client = client(&[("Use-As-Dictionary", r#"match="/app/data""#), FRESH]);
            assert!(client.cookies.set_cookie(&Url::parse("https://sub.site.test/").unwrap(), "a=1; Domain=site.test"));
            assert!(client.cookies.set_cookie(&Url::parse("https://other.test/").unwrap(), "b=2"));
            // A stored response answers only requests with the same cookies.
            client.fetch(FetchRequest::cors(url("dict"), url("").origin())).unwrap();
            respond(&mut client, "clear", &[("Clear-Site-Data", value)], b"");
            client.fetch(FetchRequest::cors(url("clear"), url("").origin())).unwrap();
            client.fetch(FetchRequest::cors(url("data"), url("").origin())).unwrap();
            assert_eq!(offered(&client).0.is_some(), offers, "{value}");
            assert_eq!(client.cookies.cookie_header(&url("")), if cookie { "a=1" } else { "" }, "{value}");
            assert_eq!(client.cookies.len(), 1 + usize::from(cookie), "other sites keep their cookies");
            client.fetch(FetchRequest::cors(url("dict"), url("").origin())).unwrap();
            assert_eq!(client.transport.requests().len(), 4 + usize::from(reloads), "{value}");
        }
    }

    #[test]
    fn dcz_rejects_concatenated_multi_frame_amplification_and_handles_max_limit() {
        // Empty valid zstd frame: magic (4) + FHD=0x20 (single segment, 1-byte FCS) + FCS=0 + final empty raw block (01 00 00).
        const EMPTY_FRAME: &[u8] = b"\x28\xb5\x2f\xfd\x20\x00\x01\x00\x00";
        let dict = vec![b'D'; 64 << 10];
        let multi: Vec<u8> = EMPTY_FRAME.iter().copied().cycle().take(EMPTY_FRAME.len() * 64).collect();
        assert!(matches!(decode_zstd(&multi, &dict, 1 << 20), Err(NetError::InvalidEncoding)));
        assert_eq!(decode_zstd(EMPTY_FRAME, &dict, usize::MAX).unwrap(), b"");
    }
}
