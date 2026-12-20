//! RFC 8010 IPP attributes. Document bytes belong to the streaming transport.

use crate::{PrintError, Result};

pub(crate) const MAX_IPP_BYTES: usize = 16 * 1024 * 1024;
// Delimiters and zero-length values can expand to many more bytes in memory.
// Count all records across the entire message, including collection members.
const MAX_RECORDS: usize = 131_072;
const MAX_DEPTH: usize = 16;
const END: u8 = 0x03;
const BEGIN_COLLECTION: u8 = 0x34;
const END_COLLECTION: u8 = 0x37;
const MEMBER_NAME: u8 = 0x4a;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Message {
    pub version: (u8, u8),
    pub code: u16,
    pub request_id: u32,
    pub groups: Vec<Group>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Group {
    pub tag: u8,
    pub attributes: Vec<Attribute>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Attribute {
    pub name: String,
    pub values: Vec<IppValue>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IppValue {
    OutOfBand(u8),
    Integer(i32),
    Boolean(bool),
    Enum(i32),
    OctetString(Vec<u8>),
    DateTime([u8; 11]),
    Resolution(i32, i32, u8),
    Range(i32, i32),
    Collection(Vec<Attribute>),
    /// Tag (textWithLanguage or nameWithLanguage), natural language, text.
    WithLanguage(u8, String, String),
    /// Preserve the syntax tag, e.g. keyword, URI, or MIME media type.
    String(u8, String),
    /// Unrecognized syntax, including the four-byte extension tag form.
    Unknown(u32, Vec<u8>),
}

impl IppValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(_, text) | Self::WithLanguage(_, _, text) => Some(text),
            _ => None,
        }
    }

    pub fn as_i32(&self) -> Option<i32> {
        match self {
            Self::Integer(n) | Self::Enum(n) => Some(*n),
            _ => None,
        }
    }

    fn tag(&self) -> Result<u32> {
        use IppValue::*;
        Ok(match self {
            OutOfBand(tag @ 0x10..=0x1f) | WithLanguage(tag @ 0x35..=0x36, ..)
                | String(tag @ 0x41..=0x49, _) => u32::from(*tag),
            Integer(_) => 0x21,
            Boolean(_) => 0x22,
            Enum(_) => 0x23,
            OctetString(_) => 0x30,
            DateTime(_) => 0x31,
            Resolution(_, _, 3 | 4) => 0x32,
            Range(_, _) => 0x33,
            Collection(_) => u32::from(BEGIN_COLLECTION),
            Unknown(tag, _) if is_unknown(*tag) => *tag,
            _ => return Err(invalid("invalid value syntax or resolution unit")),
        })
    }
}

impl Group {
    pub fn values(&self, name: &str) -> &[IppValue] {
        self.attributes.iter().find(|a| a.name == name).map_or(&[], |a| &a.values)
    }
}

impl Message {
    pub fn values(&self, name: &str) -> &[IppValue] {
        self.groups.iter().map(|g| g.values(name)).find(|v| !v.is_empty()).unwrap_or_default()
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut bytes = vec![self.version.0, self.version.1];
        bytes.extend(self.code.to_be_bytes());
        bytes.extend(self.request_id.to_be_bytes());
        let mut remaining = MAX_RECORDS;
        for group in &self.groups {
            check_group(group.tag)?;
            count_record(&mut remaining)?;
            bytes.push(group.tag);
            encode_attributes(&mut bytes, &group.attributes, 0, &mut remaining)?;
        }
        bytes.push(END);
        if bytes.len() > MAX_IPP_BYTES {
            return Err(invalid("attribute block too large"));
        }
        Ok(bytes)
    }

    /// Returns the parsed attributes and the offset of any following document.
    pub fn decode(bytes: &[u8]) -> Result<(Self, usize)> {
        let limit = bytes.len().min(MAX_IPP_BYTES);
        let mut input = &bytes[..limit];
        let [major, minor] = take(&mut input)?;
        let code = u16::from_be_bytes(take(&mut input)?);
        let request_id = u32::from_be_bytes(take(&mut input)?);
        let mut groups = Vec::new();
        let mut remaining = MAX_RECORDS;
        loop {
            let [tag] = take(&mut input)?;
            if tag == END {
                let message = Self { version: (major, minor), code, request_id, groups };
                return Ok((message, limit - input.len()));
            }
            check_group(tag)?;
            count_record(&mut remaining)?;
            let attributes = decode_attributes(&mut input, 0, &mut remaining)?;
            groups.push(Group { tag, attributes });
        }
    }
}

fn invalid(reason: &str) -> PrintError {
    PrintError::Invalid(format!("IPP {reason}"))
}

fn check_group(tag: u8) -> Result<()> {
    if !(1..=0x0f).contains(&tag) || tag == END {
        return Err(invalid("invalid group delimiter"));
    }
    Ok(())
}

fn check_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 255 {
        return Err(invalid("invalid attribute name length"));
    }
    Ok(())
}

fn count_record(remaining: &mut usize) -> Result<()> {
    *remaining = remaining.checked_sub(1).ok_or_else(|| invalid("too many records"))?;
    Ok(())
}

fn put_length(out: &mut Vec<u8>, len: usize) -> Result<()> {
    let len = i16::try_from(len).map_err(|_| invalid("field too long"))?;
    out.extend(len.to_be_bytes());
    Ok(())
}

fn put_field(out: &mut Vec<u8>, field: &[u8]) -> Result<()> {
    put_length(out, field.len())?;
    out.extend_from_slice(field);
    Ok(())
}

fn encode_attributes(out: &mut Vec<u8>, attributes: &[Attribute], depth: usize, remaining: &mut usize) -> Result<()> {
    if depth > MAX_DEPTH {
        return Err(invalid("nested collections too deep"));
    }
    for attr in attributes {
        check_name(&attr.name)?;
        if attr.values.is_empty() {
            return Err(invalid("attribute has no value"));
        }
        // Collections use a separate memberAttrName record. Every actual value
        // there has zero name length, just like continuations in a group.
        if depth > 0 {
            count_record(remaining)?;
            out.extend([MEMBER_NAME, 0, 0]);
            put_field(out, attr.name.as_bytes())?;
        }
        for (index, value) in attr.values.iter().enumerate() {
            count_record(remaining)?;
            use IppValue::*;
            let tag = value.tag()?;
            if tag >= 0x100 {
                out.push(0x7f);
                out.extend(tag.to_be_bytes());
            } else {
                out.push(tag as u8);
            }
            put_field(out, if depth == 0 && index == 0 { attr.name.as_bytes() } else { &[] })?;
            match value {
                OutOfBand(_) => put_field(out, &[])?,
                Integer(n) | Enum(n) => put_field(out, &n.to_be_bytes())?,
                Boolean(b) => put_field(out, &[*b as u8])?,
                OctetString(data) | Unknown(_, data) => put_field(out, data)?,
                DateTime(stamp) => put_field(out, stamp)?,
                Range(a, b) | Resolution(a, b, _) => {
                    let resolution = matches!(value, Resolution(..));
                    put_length(out, if resolution { 9 } else { 8 })?;
                    out.extend(a.to_be_bytes());
                    out.extend(b.to_be_bytes());
                    if let Resolution(_, _, unit) = value {
                        out.push(*unit);
                    }
                }
                Collection(members) => {
                    put_field(out, &[])?;
                    encode_attributes(out, members, depth + 1, remaining)?;
                    count_record(remaining)?;
                    out.extend([END_COLLECTION, 0, 0, 0, 0]);
                }
                WithLanguage(_, lang, text) => {
                    put_length(out, lang.len() + text.len() + 4)?;
                    put_field(out, lang.as_bytes())?;
                    put_field(out, text.as_bytes())?;
                }
                String(_, text) => put_field(out, text.as_bytes())?,
            }
            if out.len() >= MAX_IPP_BYTES {
                return Err(invalid("attribute block too large"));
            }
        }
    }
    Ok(())
}

fn is_unknown(tag: u32) -> bool {
    matches!(tag, 0x20 | 0x24..=0x2f | 0x38..=0x40 | 0x4b..=0x7e | 0x100..=0x7fff_ffff)
}

fn take<const N: usize>(input: &mut &[u8]) -> Result<[u8; N]> {
    let (head, tail) = input.split_first_chunk().ok_or_else(|| invalid("truncated message"))?;
    *input = tail;
    Ok(*head)
}

fn field<'a>(input: &mut &'a [u8]) -> Result<&'a [u8]> {
    let len = i16::from_be_bytes(take(input)?);
    let len = usize::try_from(len).map_err(|_| invalid("negative field length"))?;
    let (head, tail) = input.split_at_checked(len).ok_or_else(|| invalid("truncated field"))?;
    *input = tail;
    Ok(head)
}

fn text(data: &[u8]) -> Result<String> {
    std::str::from_utf8(data).map(str::to_owned).map_err(|_| invalid("invalid UTF-8"))
}

fn decode_attributes(input: &mut &[u8], depth: usize, remaining: &mut usize) -> Result<Vec<Attribute>> {
    if depth > MAX_DEPTH {
        return Err(invalid("nested collections too deep"));
    }
    let mut attrs: Vec<Attribute> = Vec::new();
    loop {
        if depth == 0 && input.first().is_some_and(|tag| *tag < 0x10) {
            return Ok(attrs);
        }
        count_record(remaining)?;
        let [tag] = take(input)?;
        let extended = if tag == 0x7f {
            let id = u32::from_be_bytes(take(input)?);
            if !(0x100..=0x7fff_ffff).contains(&id) {
                return Err(invalid("invalid extension tag"));
            }
            id
        } else {
            u32::from(tag)
        };
        let name = field(input)?;
        let mut data = field(input)?;
        if depth > 0 && !name.is_empty() {
            return Err(invalid("nonempty name inside collection"));
        }
        if tag == MEMBER_NAME || tag == END_COLLECTION {
            if depth == 0 || attrs.last().is_some_and(|a| a.values.is_empty()) {
                return Err(invalid("misplaced collection marker"));
            }
            if tag == END_COLLECTION {
                if !data.is_empty() {
                    return Err(invalid("nonempty endCollection"));
                }
                return Ok(attrs);
            }
        }
        if !name.is_empty() || tag == MEMBER_NAME {
            let name = text(if tag == MEMBER_NAME { data } else { name })?;
            check_name(&name)?;
            attrs.push(Attribute { name, values: Vec::new() });
            if tag == MEMBER_NAME {
                continue;
            }
        }
        let attr = attrs.last_mut().ok_or_else(|| invalid("value without attribute name"))?;
        use IppValue::*;
        let value = match tag {
            0x10..=0x1f if data.is_empty() => OutOfBand(tag),
            0x21 if data.len() == 4 => Integer(i32::from_be_bytes(take(&mut data)?)),
            0x22 if data == [0] || data == [1] => Boolean(data[0] != 0),
            0x23 if data.len() == 4 => Enum(i32::from_be_bytes(take(&mut data)?)),
            0x30 => OctetString(data.to_vec()),
            0x31 if data.len() == 11 => DateTime(take(&mut data)?),
            0x32 if data.len() == 9 && matches!(data[8], 3 | 4) => {
                let x = i32::from_be_bytes(take(&mut data)?);
                let y = i32::from_be_bytes(take(&mut data)?);
                Resolution(x, y, data[0])
            }
            0x33 if data.len() == 8 => {
                Range(i32::from_be_bytes(take(&mut data)?), i32::from_be_bytes(take(&mut data)?))
            }
            BEGIN_COLLECTION if data.is_empty() => Collection(decode_attributes(input, depth + 1, remaining)?),
            0x35 | 0x36 => {
                let language = text(field(&mut data)?)?;
                let string = text(field(&mut data)?)?;
                if !data.is_empty() {
                    return Err(invalid("trailing bytes in localized string"));
                }
                WithLanguage(tag, language, string)
            }
            0x41..=0x49 => String(tag, text(data)?),
            _ if is_unknown(extended) => Unknown(extended, data.to_vec()),
            _ => return Err(invalid("malformed value")),
        };
        attr.values.push(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use IppValue::*;

    const PRINT_JOB: &[u8] = b"\x02\0\0\x02\x01\x02\x03\x04\
        \x01\
        \x47\0\x12attributes-charset\0\x05utf-8\
        \x48\0\x1battributes-natural-language\0\x02en\
        \x45\0\x0bprinter-uri\0\x19ipp://127.0.0.1/ipp/print\
        \x02\
        \x33\0\x0bpage-ranges\0\x08\0\0\0\x01\0\0\0\x03\
        \x33\0\0\0\x08\0\0\0\x05\0\0\0\x05\
        \x34\0\x09media-col\0\0\
          \x4a\0\0\0\x0amedia-size\
          \x34\0\0\0\0\
            \x4a\0\0\0\x0bx-dimension\
            \x21\0\0\0\x04\0\0\x52\x08\
            \x4a\0\0\0\x0by-dimension\
            \x21\0\0\0\x04\0\0\x74\x04\
          \x37\0\0\0\0\
          \x4a\0\0\0\x0cmedia-source\
          \x44\0\0\0\x06tray-1\
        \x37\0\0\0\0\
        \x03";

    fn attribute(name: &str, value: IppValue) -> Attribute {
        Attribute { name: name.into(), values: vec![value] }
    }

    #[test]
    fn print_job_wire_and_document_boundary() {
        let mut bytes = PRINT_JOB.to_vec();
        bytes.extend(b"%PDF-1.7\n");
        let (message, offset) = Message::decode(&bytes).unwrap();
        assert_eq!(&bytes[offset..], b"%PDF-1.7\n");
        assert_eq!((message.version, message.code, message.request_id), ((2, 0), 2, 0x01020304));
        assert_eq!(message.groups.len(), 2);
        assert_eq!(message.groups[0].tag, 1);
        assert_eq!(message.groups[1].tag, 2);
        assert_eq!(message.values("attributes-charset")[0].as_str(), Some("utf-8"));
        assert_eq!(message.values("page-ranges"), [Range(1, 3), Range(5, 5)]);
        assert_eq!(message.values("media-col"), [Collection(vec![
            attribute("media-size", Collection(vec![
                attribute("x-dimension", Integer(21000)),
                attribute("y-dimension", Integer(29700)),
            ])),
            attribute("media-source", String(0x44, "tray-1".into())),
        ])]);
        assert_eq!(message.encode().unwrap(), PRINT_JOB);
        for n in 0..PRINT_JOB.len() {
            assert!(Message::decode(&PRINT_JOB[..n]).is_err(), "accepted prefix {n}");
        }
    }

    #[test]
    fn round_trip_value_syntaxes_and_repeated_groups() {
        let mut values = vec![
            Integer(-3), Boolean(false), Boolean(true), Enum(9),
            OctetString(vec![0, 3, 0xff]), DateTime([7, 233, 12, 31, 23, 59, 59, 0, b'+', 0, 0]),
            Resolution(600, 300, 3), Resolution(118, 118, 4), Range(-20, 200),
            WithLanguage(0x35, "fr".into(), "Prêt".into()),
            WithLanguage(0x36, "en".into(), "Letter".into()),
            Unknown(0x4b, vec![2]), Unknown(0x01020304, vec![0, 1, 2]),
            Collection(vec![Attribute {
                name: "media-source".into(),
                values: vec![String(0x44, "tray-1".into()), String(0x44, "tray-2".into())],
            }]),
        ];
        values.extend((0x10..=0x13).map(OutOfBand));
        values.extend((0x41..=0x49).map(|tag| String(tag, "value".into())));
        let mut attributes = vec![attribute("job-id", Integer(23))];
        for (i, value) in values.into_iter().enumerate() {
            attributes.push(attribute(&format!("value-{i}"), value));
        }
        let message = Message {
            version: (1, 1), code: 0, request_id: 7,
            groups: vec![Group { tag: 2, attributes }, Group {
                tag: 2, attributes: vec![attribute("job-id", Integer(42))],
            }],
        };
        let bytes = message.encode().unwrap();
        let (parsed, used) = Message::decode(&bytes).unwrap();
        assert_eq!(used, bytes.len());
        assert_eq!(parsed.values("job-id")[0].as_i32(), Some(23));
        assert_eq!(parsed.groups[1].values("job-id")[0].as_i32(), Some(42));
        assert!(parsed.values("missing").is_empty());
        assert_eq!(parsed, message);
    }

    #[test]
    fn reject_invalid_lengths_markers_and_continuations() {
        let malformed: &[&[u8]] = &[
            b"\x21\0\0\0\x04\0\0\0\x01",
            b"\x21\0\x01a\0\x05\0\0\0\0\0",
            b"\x22\0\x01a\0\x01\x02",
            b"\x10\0\x01a\0\x01\0",
            b"\x44\0\x01a\xff\xff",
            b"\x35\0\x01a\0\x06\0\x02en\0\x01",
            b"\x4a\0\0\0\x01x",
            b"\x37\0\0\0\0",
            b"\x34\0\x01a\0\0\x37\0\0\0\x01x",
            b"\x34\0\x01a\0\0\x4a\0\0\0\x01x\x37\0\0\0\0",
            b"\x34\0\x01a\0\0\x44\0\x01x\0\x01y\x37\0\0\0\0",
            b"\x34\0\x01a\0\0\x44\0\0\0\x01x\x37\0\0\0\0",
        ];
        for &case in malformed {
            let bytes = [&PRINT_JOB[..9], case, &[END]].concat();
            assert!(Message::decode(&bytes).is_err(), "accepted {case:?}");
        }
        let mut message = Message::decode(PRINT_JOB).unwrap().0;
        message.groups[0].attributes.push(attribute("a", OctetString(vec![0; 32768])));
        assert!(message.encode().is_err());
    }

    #[test]
    fn depth_and_record_limits_include_collection_members() {
        let mut attrs = vec![attribute("a", Integer(12))];
        for _ in 0..MAX_DEPTH {
            attrs = vec![attribute("a", Collection(attrs))];
        }
        let mut bytes = Vec::new();
        let mut budget = MAX_RECORDS;
        encode_attributes(&mut bytes, &attrs, 0, &mut budget).unwrap();
        bytes.push(END);
        let mut remaining = MAX_RECORDS - budget;
        assert_eq!(decode_attributes(&mut bytes.as_slice(), 0, &mut remaining).unwrap(), attrs);
        assert_eq!(remaining, 0);
        let mut insufficient = MAX_RECORDS - budget - 1;
        assert!(decode_attributes(&mut bytes.as_slice(), 0, &mut insufficient).is_err());

        let mut nested = bytes[..6].to_vec();
        nested.extend(b"\x4a\0\0\0\x01a\x34\0\0\0\0");
        nested.extend_from_slice(&bytes[6..bytes.len() - 1]);
        nested.extend([END_COLLECTION, 0, 0, 0, 0, END]);
        assert!(decode_attributes(&mut nested.as_slice(), 0, &mut budget).is_err());
        let deeper = [attribute("a", Collection(attrs))];
        assert!(encode_attributes(&mut Vec::new(), &deeper, 0, &mut budget).is_err());
    }
}
