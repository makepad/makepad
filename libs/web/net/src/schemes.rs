use crate::{mime::MimeType, url::percent_bytes, NetError, NetLimits, Origin, RawHttpResponse, Url};
use std::collections::HashMap;

struct Blob {
    owner: Origin,
    mime: String,
    data: Vec<u8>,
}
#[derive(Default)]
pub struct BlobRegistry(HashMap<String, Blob>);
impl BlobRegistry {
    pub fn register(&mut self, owner: &Origin, mime: &str, data: Vec<u8>) -> Result<Url, NetError> {
        if !mime.bytes().all(|b| (32..=126).contains(&b)) {
            return Err(NetError::InvalidHttp("invalid media type"));
        }
        let mut bytes = [0; 16];
        makepad_network::os_random(&mut bytes)?;
        bytes[6] = 0x40 | (bytes[6] & 15);
        bytes[8] = 0x80 | (bytes[8] & 63);
        let id = u128::from_be_bytes(bytes);
        let key = format!(
            "blob:{owner}/{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
            id >> 96,
            (id >> 80) as u16,
            (id >> 64) as u16,
            (id >> 48) as u16,
            id & 0xffffffffffff
        );
        let mut url = Url::parse(&key)?;
        url.set_blob_owner(owner);
        self.0.insert(
            key,
            Blob {
                owner: owner.clone(),
                mime: mime.into(),
                data,
            },
        );
        Ok(url)
    }
    pub fn revoke(&mut self, owner: &Origin, url: &Url) -> bool {
        let key = url.without_fragment();
        if self.0.get(&key).is_some_and(|b| &b.owner == owner) {
            self.0.remove(&key);
            true
        } else {
            false
        }
    }
    fn get(&self, owner: &Origin, url: &Url, limit: usize) -> Result<RawHttpResponse, NetError> {
        let blob = self
            .0
            .get(&url.without_fragment())
            .filter(|b| &b.owner == owner)
            .ok_or(NetError::BlobNotFound)?;
        if blob.data.len() > limit {
            return Err(NetError::ResponseTooLarge);
        }
        Ok(RawHttpResponse {
            status: 200,
            headers: vec![
                ("Content-Length".into(), blob.data.len().to_string()),
                ("Content-Type".into(), blob.mime.clone()),
            ],
            body: blob.data.clone(),
        })
    }
}

fn response(mime: String, body: Vec<u8>) -> RawHttpResponse {
    RawHttpResponse {
        status: 200,
        headers: vec![("Content-Type".into(), mime)],
        body,
    }
}
fn data_url(url: &Url, limit: usize) -> Result<RawHttpResponse, NetError> {
    let source = url.without_fragment();
    let (meta, data) = source["data:".len()..]
        .split_once(',')
        .ok_or(NetError::InvalidDataUrl)?;
    let mut meta = meta.trim_matches(|c| matches!(c, ' ' | '\t' | '\r' | '\n' | '\x0c'));
    let mut base64 = false;
    if meta.len() >= 6 && meta.as_bytes()[meta.len() - 6..].eq_ignore_ascii_case(b"base64") {
        let prefix = meta[..meta.len() - 6].trim_end_matches(' ');
        if let Some(before_semi) = prefix.strip_suffix(';') {
            meta = before_semi;
            base64 = true;
        }
    }
    let candidate = if meta.starts_with(';') {
        format!("text/plain{meta}")
    } else {
        meta.to_owned()
    };
    let mime = MimeType::parse(&candidate)
        .map(|m| m.serialize())
        .unwrap_or_else(|| "text/plain;charset=US-ASCII".into());
    let decoded = percent_bytes(data.as_bytes());
    let bytes = if base64 {
        let mut input = Vec::new();
        let max_encoded = limit.div_ceil(3).saturating_mul(4);
        for b in decoded.filter(|b| !matches!(b, b' ' | b'\n' | b'\r' | b'\t' | 12)) {
            if input.len() == max_encoded {
                return Err(NetError::ResponseTooLarge);
            }
            input.push(b);
        }
        let digits = input.iter().position(|&b| b == b'=').unwrap_or(input.len());
        let pad = input.len() - digits;
        if digits % 4 == 1
            || pad > 2
            || (pad > 0 && input.len() % 4 != 0)
            || !input[digits..].iter().all(|&b| b == b'=')
            || !input[..digits]
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
        {
            return Err(NetError::InvalidDataUrl);
        }
        if digits / 4 * 3 + digits % 4 * 3 / 4 > limit {
            return Err(NetError::ResponseTooLarge);
        }
        while input.len() % 4 != 0 {
            input.push(b'=');
        }
        makepad_base64::base64_decode(&input).map_err(|_| NetError::InvalidDataUrl)?
    } else {
        let mut bytes = Vec::new();
        for b in decoded {
            if bytes.len() == limit {
                return Err(NetError::ResponseTooLarge);
            }
            bytes.push(b);
        }
        bytes
    };
    Ok(response(mime, bytes))
}
pub(crate) fn fetch_local(
    url: &Url,
    owner: &Origin,
    blobs: &BlobRegistry,
    limits: &NetLimits,
) -> Result<RawHttpResponse, NetError> {
    let limit = limits.max_body_bytes.min(limits.max_decompressed_bytes);
    match url.scheme() {
        "about" if matches!(url.path(), "blank" | "srcdoc") => {
            Ok(response("text/html;charset=utf-8".into(), vec![]))
        }
        "data" => data_url(url, limit),
        "blob" => blobs.get(owner, url, limit),
        _ => Err(NetError::UnsupportedScheme),
    }
}
