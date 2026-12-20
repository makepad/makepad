//! Length-delimited messages for Apple's Core ML Model Format, MILSpec v1.
#![forbid(unsafe_code)]

#[derive(Default)]
pub(super) struct Message(pub Vec<u8>);

impl Message {
    pub fn varint(&mut self, mut value: u64) {
        while value >= 128 {
            self.0.push(value as u8 | 128);
            value >>= 7;
        }
        self.0.push(value as u8);
    }

    pub fn number(&mut self, tag: u64, value: u64) {
        self.varint(tag << 3);
        self.varint(value);
    }

    pub fn bytes(&mut self, tag: u64, value: &[u8]) {
        self.varint(tag << 3 | 2);
        self.varint(value.len() as u64);
        self.0.extend_from_slice(value);
    }

    pub fn string(&mut self, tag: u64, value: &str) {
        self.bytes(tag, value.as_bytes());
    }

    pub fn field(&mut self, tag: u64, encode: impl FnOnce(&mut Message)) {
        let mut inner = Message::default();
        encode(&mut inner);
        self.bytes(tag, &inner.0);
    }

    pub fn entry(&mut self, tag: u64, key: &str, encode: impl FnOnce(&mut Message)) {
        self.field(tag, |entry| {
            entry.string(1, key);
            entry.field(2, encode);
        });
    }
}
