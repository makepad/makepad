use crate::NetError;
use std::{collections::BTreeMap, sync::RwLock};

#[derive(Clone, Debug)]
pub enum KvOp {
    Put(String, Vec<u8>),
    Delete(String),
}

pub trait KvStore: Send + Sync {
    fn get(&self, key: &str) -> Option<Vec<u8>>;
    fn put(&self, key: &str, val: &[u8]) -> Result<(), NetError> {
        self.apply_batch(&[KvOp::Put(key.into(), val.into())])
    }
    fn delete(&self, key: &str) -> Result<(), NetError> {
        self.apply_batch(&[KvOp::Delete(key.into())])
    }
    fn list_prefix(&self, prefix: &str) -> Vec<String>;
    /// Publish all operations together. On error the prior contents remain visible.
    fn apply_batch(&self, ops: &[KvOp]) -> Result<(), NetError>;
    fn flush(&self) -> Result<(), NetError> { Ok(()) }
    fn approx_bytes(&self) -> usize;
}

#[derive(Default)]
pub struct MemoryKvStore(RwLock<BTreeMap<String, Vec<u8>>>);
impl KvStore for MemoryKvStore {
    fn get(&self, key: &str) -> Option<Vec<u8>> {
        self.0.read().unwrap().get(key).cloned()
    }
    fn apply_batch(&self, ops: &[KvOp]) -> Result<(), NetError> {
        let ops = ops.to_vec();
        let mut replaced = Vec::with_capacity(ops.len());
        let mut map = self.0.write().unwrap();
        for op in ops {
            replaced.push(match op {
                KvOp::Put(k, v) => map.insert(k, v),
                KvOp::Delete(k) => map.remove(&k),
            });
        }
        drop(map);
        Ok(())
    }
    fn list_prefix(&self, prefix: &str) -> Vec<String> {
        self.0.read().unwrap().range(prefix.to_owned()..)
            .take_while(|(k, _)| k.starts_with(prefix))
            .map(|(k, _)| k.clone()).collect()
    }
    fn approx_bytes(&self) -> usize {
        self.0.read().unwrap().iter().map(|(k, v)| k.len() + v.len()).sum()
    }
}
