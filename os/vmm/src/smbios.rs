//! SMBIOS 3.0 tables: what the guest shows as the machine's make, model and serial number.
//!
//! Only the system and its enclosure are described. The firmware adds an entry about itself, and
//! processors and memory come from ACPI and the memory map.

/// The names of the tables in the firmware configuration device.
pub const ANCHOR_FILE: &str = "etc/smbios/smbios-anchor";
pub const TABLES_FILE: &str = "etc/smbios/smbios-tables";

/// Software licences may be bound to these. NUL bytes are left out of the tables.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct System {
    pub manufacturer: String,
    pub product: String,
    pub version: String,
    pub serial: String,
    /// As the table holds it: the first three fields are little-endian.
    pub uuid: [u8; 16],
}

/// One structure: its fixed part after the header, then its strings.
fn structure(kind: u8, handle: u16, fields: &[u8], strings: &[&str]) -> Vec<u8> {
    let mut out = vec![kind, 4 + fields.len() as u8];
    out.extend(handle.to_le_bytes());
    out.extend(fields);
    for string in strings {
        out.extend(string.bytes());
        out.push(0);
    }
    if strings.is_empty() {
        out.push(0);
    }
    out.push(0);
    out
}

impl System {
    /// The entry point, whose address field the firmware fills in, and the structures.
    pub fn tables(&self) -> [Vec<u8>; 2] {
        // A NUL byte or an empty string would end its structure early.
        let shown = |text: &'_ String| {
            let text = text.replace('\0', "");
            if text.is_empty() { "Not Specified".to_string() } else { text }
        };
        let strings = [&self.manufacturer, &self.product, &self.version, &self.serial].map(shown);
        let [manufacturer, product, version, serial] = strings.each_ref().map(String::as_str);
        const POWER_SWITCH: u8 = 6;
        let system = [&[1, 2, 3, 4][..], &self.uuid, &[POWER_SWITCH, 0, 0]].concat();
        const OTHER: u8 = 1;
        const UNKNOWN: u8 = 2;
        const SAFE: u8 = 3;
        let mut enclosure = vec![1, OTHER, 2, 3, 0, SAFE, SAFE, SAFE, UNKNOWN];
        enclosure.extend([0; 9]); // vendor data, height, power cords, no contained elements, no SKU
        let tables = [
            structure(1, 0x100, &system, &[manufacturer, product, version, serial]),
            structure(3, 0x300, &enclosure, &[manufacturer, version, serial]),
            structure(127, 0x7F00, &[], &[]),
        ].concat();

        let mut anchor = b"_SM3_\0\x18\x03\0\0\x01\0".to_vec();
        anchor.extend((tables.len() as u32).to_le_bytes());
        anchor.extend([0; 8]);
        anchor[5] = anchor.iter().fold(0u8, |sum, &b| sum.wrapping_sub(b));
        [anchor, tables]
    }
}

#[test]
fn structures_end_where_their_strings_do() {
    let system = System {
        manufacturer: "Ma\0\0ker".into(), product: "Model\0".into(), version: "\0".into(), serial: "S-1".into(), uuid: *b"0123456789abcdef",
    };
    let [anchor, tables] = system.tables();
    assert_eq!((anchor.len(), anchor[6], anchor.iter().fold(0u8, |a, &b| a.wrapping_add(b))), (24, 24, 0));
    assert_eq!(anchor[12..16], (tables.len() as u32).to_le_bytes());
    let (mut rest, mut found) = (&tables[..], Vec::new());
    while !rest.is_empty() {
        let (fields, tail) = rest.split_at(rest[1].into());
        let end = tail.windows(2).position(|w| w == [0, 0]).unwrap();
        let strings: Vec<_> = tail[..end].split(|&b| b == 0).map(|s| std::str::from_utf8(s).unwrap()).collect();
        found.push((fields[0], fields.len(), strings));
        rest = &tail[end + 2..];
    }
    assert_eq!(found, [
        (1, 27, vec!["Maker", "Model", "Not Specified", "S-1"]), (3, 22, vec!["Maker", "Not Specified", "S-1"]), (127, 4, vec![""]),
    ]);
    assert_eq!(tables[8..24], system.uuid);
}
