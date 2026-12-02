//! Client and record format for the local `snapshot/1` service. Document bytes are opaque.

use crate::conn::CLOSE_NORMAL;
use crate::{frames, Conn, Event};
use makepad_strict_json::{obj, parse, s, Value};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitRef {
    pub repo: String,
    pub commit: String,
    pub path: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub media: String,
    pub name: String,
    pub git: Option<GitRef>,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Mine,
    Peer,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opens {
    pub media: String,
    pub peer: bool,
}

pub fn encode(snapshot: &Snapshot) -> Vec<u8> {
    let mut fields = vec![("media", s(&snapshot.media)), ("name", s(&snapshot.name))];
    if let Some(git) = &snapshot.git {
        fields.push(("git", obj(vec![("repo", s(&git.repo)), ("commit", s(&git.commit)), ("path", s(&git.path))])));
    }
    frames::encode_record(&obj(fields).to_json(), &snapshot.bytes)
}

fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str, String> {
    v.get(key).and_then(Value::as_str).ok_or_else(|| format!("missing or invalid snapshot {key}"))
}

fn media_type(media: &str) -> Result<&str, String> {
    let token = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".+-".contains(&b));
    if media.len() <= 127 && media.split_once('/').is_some_and(|(ty, sub)| token(ty) && token(sub)) {
        Ok(media)
    } else {
        Err("invalid snapshot media type".into())
    }
}

fn plain(s: &str, max: usize) -> bool {
    s.len() <= max && !s.chars().any(char::is_control)
}

fn git_ref(v: &Value) -> Result<GitRef, String> {
    let repo = field(v, "repo")?;
    let address = repo.split_once("://").map_or(repo, |(_, rest)| rest);
    let authority = address.trim_start_matches('/').split(['/', '?', '#']).next().unwrap_or("");
    if repo.is_empty() || !plain(repo, 1024) || authority.contains('@') {
        return Err("invalid snapshot git repo".into());
    }
    let commit = field(v, "commit")?;
    if !matches!(commit.len(), 40 | 64) || !commit.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err("invalid snapshot git commit".into());
    }
    let path = field(v, "path")?;
    let drive = path.as_bytes().first().is_some_and(u8::is_ascii_alphabetic) && path.as_bytes().get(1) == Some(&b':');
    if path.is_empty() || !plain(path, 1024) || drive || path.starts_with(['/', '\\']) || path.split(['/', '\\']).any(|part| part == "..") {
        return Err("invalid snapshot git path".into());
    }
    Ok(GitRef { repo: repo.into(), commit: commit.into(), path: path.into() })
}

pub fn decode(msg: &[u8]) -> Result<Snapshot, String> {
    let record = frames::decode_record(msg)?;
    let v = parse(record.json.as_bytes())?;
    let media = media_type(field(&v, "media")?)?;
    let name = field(&v, "name")?;
    if !plain(name, 256) {
        return Err("invalid snapshot document name".into());
    }
    let git = v.get("git").map(git_ref).transpose()?;
    Ok(Snapshot { media: media.into(), name: name.into(), git, bytes: record.bytes })
}

// One DATA message followed by a normal close. Preserve a refusal even if it follows DATA.
fn request(conn: &Conn, args: &str, bytes: Option<&[u8]>) -> Result<Vec<u8>, String> {
    let ch = conn.open("snapshot", args).map_err(|e| e.1)?;
    let send_error = bytes.and_then(|b| ch.send(b.to_vec()).err());
    let mut reply = None;
    loop {
        match ch.recv() {
            Some(Event::Opened(_)) => {}
            Some(Event::Data(data)) if reply.is_none() => reply = Some(data),
            Some(Event::Data(_)) => return Err("extra snapshot response".into()),
            Some(Event::Closed(code, reason)) if code != CLOSE_NORMAL || !reason.is_empty() => {
                return Err(if reason.is_empty() { "snapshot request failed".into() } else { reason });
            }
            Some(Event::Closed(..)) => {
                if let Some(err) = send_error { return Err(err.to_string()); }
                return reply.ok_or_else(|| "missing snapshot response".into());
            }
            None => return Err("snapshot link lost".into()),
        }
    }
}

pub fn get(conn: &Conn) -> Result<Snapshot, String> {
    decode(&request(conn, "op=get", None)?)
}

pub fn open(conn: &Conn, media: &str, origin: Origin, bytes: &[u8]) -> Result<String, String> {
    let media = media_type(media)?;
    let origin = match origin { Origin::Mine => "mine", Origin::Peer => "peer" };
    let reply = request(conn, &format!("op=open media={media} origin={origin}"), Some(bytes))?;
    let v = parse(&reply)?;
    let name = field(&v, "opened")?;
    if !plain(name, 256) { return Err("invalid opened document name".into()); }
    Ok(name.into())
}

fn decode_caps(reply: &[u8]) -> Result<Vec<Opens>, String> {
    let v = parse(reply)?;
    let list = v.get("opens").and_then(Value::as_arr).ok_or("missing snapshot opens")?;
    list.iter().map(|entry| Ok(Opens {
        media: media_type(field(entry, "media")?)?.into(),
        peer: entry.get("peer").and_then(Value::as_bool).ok_or("invalid snapshot peer capability")?,
    })).collect()
}

pub fn caps(conn: &Conn) -> Result<Vec<Opens>, String> {
    decode_caps(&request(conn, "op=caps", None)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_records_round_trip_and_refuse_invalid_metadata() {
        let mut shot = Snapshot {
            media: "application/vnd.plate+zip".into(), name: "A \"fold\"".into(),
            git: None, bytes: vec![0, 255, 42],
        };
        assert_eq!(decode(&encode(&shot)).unwrap(), shot);
        shot.git = Some(GitRef {
            repo: "https://example.org/art".into(), commit: "ab".repeat(20), path: "forms/a b".into(),
        });
        assert_eq!(decode(&encode(&shot)).unwrap(), shot);
        assert!(decode(&encode(&shot)[..8]).is_err(), "truncated header");
        assert!(decode(&[255; 4]).is_err(), "oversized declared header");
        assert!(decode(&[1, 0, 0, 0, 255]).is_err(), "non-UTF-8 header");
        for bad in ["text/UPPER", "type/two/parts", "/sub", "text/", &format!("a/{}", "b".repeat(126))] {
            shot.media = bad.into();
            assert!(decode(&encode(&shot)).is_err(), "invalid media");
        }
        shot.media = "model/plate".into();
        for name in ["two\nlines", &"é".repeat(129)] {
            shot.name = name.into();
            assert!(decode(&encode(&shot)).is_err(), "invalid document name");
        }
        shot.name.clear();
        for repo in ["https://a@example.org/art", "https://a:b@example.org/art", "https://example.org/\n", &"r".repeat(1025)] {
            shot.git.as_mut().unwrap().repo = repo.into();
            assert!(decode(&encode(&shot)).is_err(), "invalid git repo");
        }
        shot.git.as_mut().unwrap().repo = "https://example.org/art".into();
        for commit in ["ab", &"A".repeat(40)] {
            shot.git.as_mut().unwrap().commit = commit.into();
            assert!(decode(&encode(&shot)).is_err(), "invalid commit");
        }
        shot.git.as_mut().unwrap().commit = "f".repeat(64);
        for path in ["a/../b", "/rooted", "a\tb", &"p".repeat(1025)] {
            shot.git.as_mut().unwrap().path = path.into();
            assert!(decode(&encode(&shot)).is_err(), "invalid git path");
        }
        shot.git.as_mut().unwrap().path = "relative".into();
        assert_eq!(decode(&encode(&shot)).unwrap(), shot);
    }

    #[test]
    fn snapshot_caps_refuse_the_whole_list_on_invalid_media() {
        assert!(decode_caps(br#"{"opens":[]}"#).unwrap().is_empty());
        assert_eq!(decode_caps(br#"{"opens":[{"media":"model/plate","peer":false}]}"#).unwrap(),
                   [Opens { media: "model/plate".into(), peer: false }]);
        assert!(decode_caps(br#"{"opens":[{"media":"model/plate","peer":true},{"media":"bad","peer":true}]}"#).is_err());
        assert!(decode_caps(br#"{"opens":[{"media":"model/plate","peer":"true"}]}"#).is_err());
    }
}
