#![forbid(unsafe_code)]
use crate::{IdbError, IdbKvBackend, TransactionState};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

/// A DOMString ordered by its original UTF-16 code units, including lone surrogates.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IdbName(pub Vec<u16>);

impl IdbName {
    pub fn as_utf16(&self) -> &[u16] {
        &self.0
    }
}

impl From<&str> for IdbName {
    fn from(name: &str) -> Self { Self(name.encode_utf16().collect()) }
}
impl From<String> for IdbName {
    fn from(name: String) -> Self { name.as_str().into() }
}
impl From<&String> for IdbName {
    fn from(name: &String) -> Self { name.as_str().into() }
}
impl From<&IdbName> for IdbName {
    fn from(name: &IdbName) -> Self { name.clone() }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyPath {
    Single(String),
    Sequence(Vec<String>),
}

impl KeyPath {
    pub fn validate(&self) -> Result<(), IdbError> {
        fn valid_path(path: &str) -> bool {
            path.is_empty()
                || path.split('.').all(|segment| {
                    let mut chars = segment.chars();
                    chars.next().is_some_and(|c| identifier_char(c, false)) && chars.all(|c| identifier_char(c, true))
                })
        }
        let valid = match self {
            Self::Single(s) => valid_path(s),
            Self::Sequence(parts) => !parts.is_empty() && parts.iter().all(|s| valid_path(s)),
        };
        if valid {
            Ok(())
        } else {
            Err(IdbError::SyntaxError)
        }
    }
}

fn identifier_char(c: char, continuation: bool) -> bool {
    if c.is_ascii() {
        return c.is_ascii_alphabetic() || matches!(c, '$' | '_') || continuation && c.is_ascii_digit();
    }
    if continuation && matches!(c, '\u{200c}' | '\u{200d}') {
        return true;
    }
    // Same Unicode inversion lists as makepad-js's lexer. Keep the engine independent of the VM.
    static START: OnceLock<Vec<u32>> = OnceLock::new();
    static CONTINUE: OnceLock<Vec<u32>> = OnceLock::new();
    let (ranges, data) = if continuation { (&CONTINUE, ID_CONTINUE) } else { (&START, ID_START) };
    let ranges = ranges.get_or_init(|| {
        let (mut value, mut shift, mut boundary) = (0, 0, 0);
        data.bytes()
            .filter_map(|b| {
                let digit = match b {
                    b'A'..=b'Z' => b - b'A',
                    b'a'..=b'z' => b - b'a' + 26,
                    b'0'..=b'9' => b - b'0' + 52,
                    b'+' => 62,
                    b'/' => 63,
                    _ => unreachable!("invalid Unicode property table"),
                };
                value |= u32::from(digit & 31) << shift;
                if digit & 32 != 0 {
                    shift += 5;
                    return None;
                }
                boundary += value;
                value = 0;
                shift = 0;
                Some(boundary)
            })
            .collect()
    });
    ranges.partition_point(|&b| b <= c as u32) % 2 == 1
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DbMetadata {
    pub name: IdbName,
    pub version: u64,
    pub next_store_id: u64,
    pub stores: BTreeMap<IdbName, StoreMeta>,
}

impl DbMetadata {
    pub fn new(name: IdbName) -> Self {
        Self { name, version: 0, next_store_id: 1, stores: BTreeMap::new() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreMeta {
    pub id: u64,
    pub key_path: Option<KeyPath>,
    pub auto_increment: bool,
    pub key_generator: u64,
    pub next_index_id: u64,
    pub indexes: BTreeMap<IdbName, IndexMeta>,
}

impl StoreMeta {
    pub fn new(id: u64, key_path: Option<KeyPath>, auto_increment: bool) -> Self {
        Self { id, key_path, auto_increment, key_generator: 1, next_index_id: 1, indexes: BTreeMap::new() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexMeta {
    pub id: u64,
    pub key_path: KeyPath,
    pub unique: bool,
    pub multi_entry: bool,
}

/// A change of the schema by an upgrade, with the names in use when script made it.
#[derive(Debug)]
pub enum SchemaChange {
    CreateStore { name: IdbName, key_path: Option<KeyPath>, auto_increment: bool },
    DeleteStore { name: IdbName },
    RenameStore { from: IdbName, to: IdbName },
    CreateIndex { store: IdbName, name: IdbName, key_path: KeyPath, unique: bool, multi_entry: bool },
    DeleteIndex { store: IdbName, name: IdbName },
    RenameIndex { store: IdbName, from: IdbName, to: IdbName },
}
impl SchemaChange {
    /// Validate and update the script-visible schema without touching any records.
    /// A new store or index gets the same id as on the worker.
    pub fn apply(&self, meta: &mut DbMetadata) -> Result<(), IdbError> {
        fn rename<T>(map: &mut BTreeMap<IdbName, T>, from: &IdbName, to: &IdbName) -> Result<(), IdbError> {
            if from != to && map.contains_key(to) { return Err(IdbError::ConstraintError); }
            let item = map.remove(from).ok_or(IdbError::NotFoundError)?;
            map.insert(to.clone(), item);
            Ok(())
        }
        match self {
            Self::CreateStore { name, key_path, auto_increment } => {
                if let Some(path) = key_path { path.validate()?; }
                if meta.stores.contains_key(name) { return Err(IdbError::ConstraintError); }
                if *auto_increment && key_path.as_ref().is_some_and(|p| !matches!(p, KeyPath::Single(s) if !s.is_empty())) {
                    return Err(IdbError::InvalidAccessError);
                }
                let id = meta.next_store_id;
                meta.next_store_id = id.checked_add(1).ok_or(IdbError::ConstraintError)?;
                meta.stores.insert(name.clone(), StoreMeta::new(id, key_path.clone(), *auto_increment));
            }
            Self::DeleteStore { name } => { meta.stores.remove(name).ok_or(IdbError::NotFoundError)?; }
            Self::RenameStore { from, to } => rename(&mut meta.stores, from, to)?,
            Self::CreateIndex { store, name, key_path, unique, multi_entry } => {
                let store = meta.stores.get_mut(store).ok_or(IdbError::NotFoundError)?;
                if store.indexes.contains_key(name) { return Err(IdbError::ConstraintError); }
                key_path.validate()?;
                if *multi_entry && matches!(key_path, KeyPath::Sequence(_)) { return Err(IdbError::InvalidAccessError); }
                let id = store.next_index_id;
                store.next_index_id = id.checked_add(1).ok_or(IdbError::ConstraintError)?;
                store.indexes.insert(name.clone(), IndexMeta { id, key_path: key_path.clone(), unique: *unique, multi_entry: *multi_entry });
            }
            Self::DeleteIndex { store, name } => {
                let store = meta.stores.get_mut(store).ok_or(IdbError::NotFoundError)?;
                store.indexes.remove(name).ok_or(IdbError::NotFoundError)?;
            }
            Self::RenameIndex { store, from, to } => {
                let store = meta.stores.get_mut(store).ok_or(IdbError::NotFoundError)?;
                rename(&mut store.indexes, from, to)?;
            }
        }
        Ok(())
    }
    /// The change in the database, over the records that are there when its turn comes.
    pub(crate) fn execute(self, tx: &mut TransactionState, kv: &dyn IdbKvBackend) -> Result<(), IdbError> {
        match self {
            Self::CreateStore { name, key_path, auto_increment } => tx.create_object_store(name, key_path, auto_increment),
            Self::DeleteStore { name } => tx.delete_object_store(kv, name),
            Self::RenameStore { from, to } => tx.rename_object_store(from, to),
            Self::CreateIndex { store, name, key_path, unique, multi_entry } => tx.create_index(kv, store, name, key_path, unique, multi_entry),
            Self::DeleteIndex { store, name } => tx.delete_index(kv, store, name),
            Self::RenameIndex { store, from, to } => tx.rename_index(store, from, to),
        }
    }
}

// Counted fields use little-endian u32 lengths. Check each declared count against the
// input before iterating it, so a truncated file can't trigger unbounded allocation.
pub(crate) struct Reader<'a>(pub &'a [u8]);
pub(crate) type CodecResult<T> = std::result::Result<T, IdbError>;

impl<'a> Reader<'a> {
    pub fn take(&mut self, n: usize) -> CodecResult<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(n).ok_or(IdbError::DataError)?;
        self.0 = rest;
        Ok(head)
    }
    pub fn u8(&mut self) -> CodecResult<u8> {
        Ok(self.take(1)?[0])
    }
    pub fn u32(&mut self) -> CodecResult<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub fn u64(&mut self) -> CodecResult<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    pub fn bool(&mut self) -> CodecResult<bool> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(IdbError::DataError),
        }
    }
    pub fn count(&mut self) -> CodecResult<usize> {
        let n = self.u32()? as usize;
        if n <= self.0.len() {
            Ok(n)
        } else {
            Err(IdbError::DataError)
        }
    }
    pub fn list<T>(&mut self, mut read: impl FnMut(&mut Self) -> CodecResult<T>) -> CodecResult<Vec<T>> {
        (0..self.count()?).map(|_| read(self)).collect()
    }
    pub fn bytes(&mut self) -> CodecResult<&'a [u8]> {
        let n = self.count()?;
        self.take(n)
    }
    pub fn string(&mut self) -> CodecResult<String> {
        String::from_utf8(self.bytes()?.to_owned()).map_err(|_| IdbError::DataError)
    }
    /// DOM strings count UTF-16 code units and retain unpaired surrogates.
    pub fn utf16(&mut self) -> CodecResult<Vec<u16>> {
        let bytes = self.count()?.checked_mul(2).ok_or(IdbError::DataError)?;
        Ok(self.take(bytes)?.chunks_exact(2).map(|p| u16::from_le_bytes([p[0], p[1]])).collect())
    }

    fn name(&mut self, legacy: bool) -> CodecResult<IdbName> {
        if legacy { self.string().map(IdbName::from) } else { self.utf16().map(IdbName) }
    }
    pub fn end(self) -> CodecResult<()> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(IdbError::DataError)
        }
    }
}

pub(crate) struct Writer(pub Vec<u8>);
impl Writer {
    pub fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    pub fn u32(&mut self, v: u32) {
        self.0.extend(v.to_le_bytes());
    }
    pub fn u64(&mut self, v: u64) {
        self.0.extend(v.to_le_bytes());
    }
    pub fn count(&mut self, n: usize) -> CodecResult<()> {
        self.u32(u32::try_from(n).map_err(|_| IdbError::QuotaExceededError)?);
        Ok(())
    }
    pub fn bytes(&mut self, b: &[u8]) -> CodecResult<()> {
        self.count(b.len())?;
        self.0.extend_from_slice(b);
        Ok(())
    }
    pub fn utf16(&mut self, units: &[u16]) -> CodecResult<()> {
        self.count(units.len())?;
        self.0.extend(units.iter().flat_map(|u| u.to_le_bytes()));
        Ok(())
    }
}

fn write_path(w: &mut Writer, path: &KeyPath) -> CodecResult<()> {
    path.validate()?;
    match path {
        KeyPath::Single(s) => {
            w.u8(1);
            w.bytes(s.as_bytes())?;
        }
        KeyPath::Sequence(paths) => {
            w.u8(2);
            w.count(paths.len())?;
            for s in paths {
                w.bytes(s.as_bytes())?;
            }
        }
    }
    Ok(())
}

fn read_path(r: &mut Reader<'_>, tag: u8) -> CodecResult<KeyPath> {
    let path = match tag {
        1 => KeyPath::Single(r.string()?),
        2 => KeyPath::Sequence(r.list(Reader::string)?),
        _ => return Err(IdbError::DataError),
    };
    path.validate()?;
    Ok(path)
}

pub fn encode_metadata(meta: &DbMetadata) -> Result<Vec<u8>, IdbError> {
    let mut w = Writer(b"IDBM02".to_vec());
    w.utf16(meta.name.as_utf16())?;
    w.u64(meta.version);
    w.u64(meta.next_store_id);
    w.count(meta.stores.len())?;
    for (name, store) in &meta.stores {
        w.utf16(name.as_utf16())?;
        w.u64(store.id);
        if let Some(path) = &store.key_path {
            write_path(&mut w, path)?;
        } else {
            w.u8(0);
        }
        w.u8(store.auto_increment.into());
        w.u64(store.key_generator);
        w.u64(store.next_index_id);
        w.count(store.indexes.len())?;
        for (name, index) in &store.indexes {
            w.utf16(name.as_utf16())?;
            w.u64(index.id);
            write_path(&mut w, &index.key_path)?;
            w.u8(index.unique.into());
            w.u8(index.multi_entry.into());
        }
    }
    Ok(w.0)
}

pub fn decode_metadata(bytes: &[u8]) -> Result<DbMetadata, IdbError> {
    let mut r = Reader(bytes);
    let legacy = match r.take(6)? {
        b"IDBM01" => true,
        b"IDBM02" => false,
        _ => return Err(IdbError::DataError),
    };
    let mut db = DbMetadata::new(r.name(legacy)?);
    db.version = r.u64()?;
    db.next_store_id = r.u64()?;
    if db.next_store_id == 0 {
        return Err(IdbError::DataError);
    }
    let mut store_ids = BTreeSet::new();
    for _ in 0..r.count()? {
        let name = r.name(legacy)?;
        let id = r.u64()?;
        let tag = r.u8()?;
        let path = if tag == 0 { None } else { Some(read_path(&mut r, tag)?) };
        let mut store = StoreMeta::new(id, path, r.bool()?);
        store.key_generator = r.u64()?;
        store.next_index_id = r.u64()?;
        if store.next_index_id == 0
            || !(1..=((1 << 53) + 1)).contains(&store.key_generator)
            || store.auto_increment
                && store.key_path.as_ref().is_some_and(|p| !matches!(p, KeyPath::Single(s) if !s.is_empty()))
        {
            return Err(IdbError::DataError);
        }
        let mut index_ids = BTreeSet::new();
        for _ in 0..r.count()? {
            let name = r.name(legacy)?;
            let id = r.u64()?;
            let tag = r.u8()?;
            let key_path = read_path(&mut r, tag)?;
            let index = IndexMeta { id, key_path, unique: r.bool()?, multi_entry: r.bool()? };
            if index.multi_entry && matches!(index.key_path, KeyPath::Sequence(_)) {
                return Err(IdbError::DataError);
            }
            if id == 0
                || id >= store.next_index_id
                || !index_ids.insert(id)
                || store.indexes.insert(name, index).is_some()
            {
                return Err(IdbError::DataError);
            }
        }
        if id == 0 || id >= db.next_store_id || !store_ids.insert(id) || db.stores.insert(name, store).is_some() {
            return Err(IdbError::DataError);
        }
    }
    r.end()?;
    Ok(db)
}

const ID_START: &str = "hCaGavBBKBEBFXBfBqOEMOFHBBBhEFBCCEBBGBBDBBBUBzCBrEImFBmBCBGpBnCbEEtBrBjBCBjDBBPCHCKDCBQBBed5CLBYhBJCEBFWEBJBDBXZHLFYBHQqB6B2BDBSBHKPQEICCCWBHBBDEDBQBNCBDOCKBIGECCWBHBCBCBCfEBBTDQJBDBWBHBCBFDBSBPCXBLICCCWBHBCBFDBeCBDPBRBBGDDBEDCBBBCDCDDDMWB0BIBDBXBQDBaDBCCCeBEIBDBXBKBFDBeDBCPCRJBDBpBCBQBFDIDYGFSDYBJBBCH6BwBBCMH6BCBBBFBYBBBKBCJBCFBBVEgBB/BIBkBbFzDrBUBQGEEDBDCHDENMBRmBBBFBCrBBtKBECHBBBECpBBEChBBECHBBBECPB5BBECjClBQQ2CCGDsTCRBaFrCDLHSNTOSONBDP0BjBBEBjC5CHpBBBFmCKfxBeCFLsBEa2BXJ1ByCB9CvBRI2BeNCKsBakBpBDKkBCLFrBCDpBEBGBCDBFgGgC2ICGCmBCGCIBBBBBBBfC1BBHBBDDBHDECGENFDBH0DBNBQNlDBEBCKBBCGGBBBBBBQCEFFEBRpB3zClHGEDCMmBBBFBC4BHBQXJHBHBHBHBHBHBHBHmRDZJHFCFE2CEFB6CBEFrBB+CRgBwBQgQguGgCt0VjCuBCtIDQKCUvBQfCwCnBJCnDCyCURBDBEBXd0BOyB+BGDBBCLcKXZdHvBcBQFBKKFBpBXDBIUXDBDyBBBDCCFCBBBYDCLHDMGCGCGJHBHBrBBOGzDdk9KMXExBkoIuLCqDmBHMFFBBKBNBFBBBCBCBsDhBrLSgCC2BoBM0DFBnEkBaGaL5CDGCGCGCDjBMBaBTBCBPCOiB7DlC1BrIdDxBvBgBNeFmBKeCkBEIBFqB+ESkBEkBEoBI0BMLBPBHBCBLBPBHBCD0BM3JJWKIYGBqBBJlCGCBBsBBCDBCXKXJfhCTBCKWKaGamB4BGCgCBPEBDBdqBdDdjBIBcb2BKWKTNSuDpC3BzBNzBNkBmBcJX6HqBGCQG4BdKBIWqBSuBVbXM1B5BCCBNtBgBZakBdBCBIjBDBMwBOEVBBBjBSBZTC/BHBBBEBPBKHvBmBICCCWBHBCBFDBSBMFeKBBCBBmBBBZBBBsB1BSEUDewBUCBB4FvBpBEkBwBUB7BrBNBnCblBH5FsB0DgCfICBCIBCBYPBBB+CICnBQBBBcBKoBHBVBLuBTBSpCnGhBfJBlBRBxBewDHBCBmBVBZGBCBgBOBXsBkITPBBNBiB8DBvC6cmDvDRkGsyChDPwhBRGZ78DFnS51Gei3B5RHfRvCReSwBQEfVFTwNtBzGgCgBZCZsBrCFBiCNgCCBBOFJ2mHpBgBhDzD9vIEBHBCBjJPBdDCBOEIsMkoCrDFNDJHKm7F1CBnCBCCBCCCEBMBBBHBhCBECIBHBcBEBFBBDHB0KCZBZBfBZBfBZBfBZBfBZBI05BfGGlI+ByEtBKHQBhKeSsBkPckHeCBvGfBDBCBHCFJCgHHBEBCBPBlG7BkCHB0lBEBbBCBBCBBKBEBBBBGBEBBBBBBDBCBBCBBBBBBBBBBCBBCEBHBEBEBBBKBRFDBFBRkqEg3pBgB+oECu0FCxpHPuTitC+QivBr6EFqpI";

const ID_CONTINUE: &str = "wBKHaEBBavBBKBBBCBFXBfBqOEMOFHBBBR1DBCCEBBGFBBBUBzCBrEBFCmFBmBCBGpBItBBBBCBCBBIbEEdLFqCEmDBICKBTCBQ7BClDO2BEBCBCuBScELFYBHHrCBhECKBTBICCCWBHBBDECJCCCEIBECBFCMKBBBCDBGECCWBHBCBCBCCBBFECCDDBHEBBHQLDBJBDBWBHBCBFCKBDBDCBPECKJHBDBICCCWBHBCBFCJCCCDHDECBFCKBBQCBGDDBEDCBBBCDCDDDMEFDDBECBGBOKQNBDBXBQCJBDBEHCBDBCCECKQEBIBDBXBKBFCJBDBEHCFDBECKBDMNBDBzBBDBFFEHFCKKGBDBSDYBJBBCHDBEGBBBIGKCCN6BFPBKnBCBBBFBYBBBXCFBBBHBKCEgBBXCGKLBBBBBEKBkBEUBSBkBJB5BqCGuCCmBBBFBCrBBtKBECHBBBECpBBEChBBECHBBBECPB5BBECjCCDJJOQQ2CCGDsTCRBaFrCDLHWJWLUMNBDBCM0CDBECCKhBDBLG5CHrBFmCKfBMEMKoBCFLsBEaGLlBcE/BBdCLGKNBIOBfCMUtCDKRJM0DM4BIKDxBCLFrBCDQDBnBF2QCGCmBCGCIBBBBBBBfC1BBHBBDDBHDECGENFDBHPCxBCTBcBNBQNzBNEBDMRBEBCKBBCGGBBBBBBQCEFFEBRpB3zClHGJMmBBBFBC4BHBPYJHBHBHBHBHBHBHBHBgBlQDZPBFCFE2CCHB/CFrBB+CRgBwBQgQguGgCt0VjCuBCtIDcUwBEKBzDlBJCnDCyCU3BEBT0BMmCKKGYDBBxBCkBMdDhCOLGfB3BJOCKGXDpCYDCQCFKGCGCGJHBHBrBBOG7DBCCKGk9KMXExBkoIuLCqDmBHMFFMBNBFBBBCBCBsDhBrLSgCC2BoBMEQQQDCYDgBFBnETKHaEBBaK6CDGCGCGCDjBMBaBTBCBPCOiB7DlC1BoEBiEdDxBPBfgBNeFrBFeCkBEIBFqB+ECKGkBEkBEoBI0BMLBPBHBCBLBPBHBCD0BM3JJWKIYGBqBBJlCGCBBsBBCDBCXKXJfhCTBCKWKaGamB4BGCgCEBCFIBDBdCDEBgBdDdjBIBeZ2BKWKTNSuDpC3BzBNzBNoBIKGmBDFBX6HqBBCDCQGyBjBKBIhBfWqBVbXJnCfQJ8BHBNZHKG1BBKEEIkBCBJlCEEBNBBjBSBlBGE+BHBBBEBPBKH7BFKGEBICCCWBHBCBFBKCCCDCBGBFHCHDFLKBBCBBmBBKBBCBBEBINCdrCFKEEemCBBIKmF2BCJXGiBhCDBLKmB5BHKGUcbCPEKGH5F7BlDqCVICBCIBCBeBCCJMKmCICuBCIBCb/BIBIqCDBSpCnDI4ChBPKGJBtBBJPKYeCWBOpCHBCBsBDBBCBJIKGGBCBlBBCBGHKGsBEK2HXJRBpBDFNL1CBvC6cmDvDRkGsyChDPwhBQWK78DFnS51G6Bm2B5RHfBKGvCBKGeCFL3BJEMKJVFTwNtBDKmGgCgBZCZsBrCE5BHRgCCBCLHJ2mHpBgBhDzD9vIEBHBCBjJPBdDCBOEIsMkoCrDFNDJHKDCxiEKmQuBCX+QFDGIICHeE0ED7N1CBnCBCCBCCCEBMBBBHBhCBECIBHBcBEBFBBDHB0KCZBZBfBZBfBZBfBZBfBZBICyBgQ3BEyBIBOBWFBPwiBfGG1GHBRCHBCBFF+BhBBwDtBDOCKEBhKfR6B2OqB2GrBlGfBWICgHHBEBCBPBlGLHpBsCEKmlBEBbBCBBCBBKBEBBBBGBEBBBBBBDBCBBCBBBBBBBBBBCBBCEBHBEBEBBBKBRFDBFBR0pDKmgBg3pBgB+oECu0FCxpHPuTitC+QivBr6EFqpImkzVwH";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{IdbEngine, OpenResult};
    use makepad_web_net::Origin;

    #[test]
    fn optimistic_schema_matches_each_worker_transition() {
        let engine = IdbEngine::default();
        let site = Origin::Tuple { scheme: "https".into(), host: "schema.example".into(), port: 443 };
        let kv = engine.store(&site).unwrap();
        let ticket = engine.open(&site, "db", None).unwrap();
        let OpenResult::Upgrade { mut tx, .. } = engine.poll_open(ticket).unwrap() else { panic!("fresh database") };
        let mut view = tx.meta_snapshot.clone();
        let create = || SchemaChange::CreateStore { name: "s".into(), key_path: None, auto_increment: true };
        for change in [
            create(),
            SchemaChange::CreateIndex { store: "s".into(), name: "i".into(), key_path: KeyPath::Single("x".into()),
                unique: false, multi_entry: true },
            SchemaChange::RenameStore { from: "s".into(), to: "other".into() },
            SchemaChange::RenameIndex { store: "other".into(), from: "i".into(), to: "j".into() },
            SchemaChange::DeleteIndex { store: "other".into(), name: "j".into() },
            SchemaChange::DeleteStore { name: "other".into() },
            create(),
        ] {
            change.apply(&mut view).unwrap();
            change.execute(&mut tx, kv.as_ref()).unwrap();
            assert_eq!(view, tx.meta_snapshot);
        }
        assert_eq!(create().apply(&mut view), Err(IdbError::ConstraintError));
        assert_eq!(view, tx.meta_snapshot);
        tx.abort();
    }
}
