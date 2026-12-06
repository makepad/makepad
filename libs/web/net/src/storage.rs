use crate::NetError;
use std::{collections::BTreeMap, sync::RwLock};

pub trait KvStore: Send + Sync {
    fn get(&self, key: &str) -> Option<Vec<u8>>;
    fn put(&self, key: &str, val: &[u8]) -> Result<(), NetError>;
    fn delete(&self, key: &str) -> Result<(), NetError>;
    fn list_prefix(&self, prefix: &str) -> Vec<String>;
}
#[derive(Default)]
pub struct MemoryKvStore(RwLock<BTreeMap<String, Vec<u8>>>);
impl KvStore for MemoryKvStore {
    fn get(&self, key: &str) -> Option<Vec<u8>> {
        self.0.read().unwrap().get(key).cloned()
    }
    fn put(&self, key: &str, val: &[u8]) -> Result<(), NetError> {
        self.0.write().unwrap().insert(key.into(), val.into());
        Ok(())
    }
    fn delete(&self, key: &str) -> Result<(), NetError> {
        self.0.write().unwrap().remove(key);
        Ok(())
    }
    fn list_prefix(&self, prefix: &str) -> Vec<String> {
        self.0
            .read()
            .unwrap()
            .range(prefix.to_owned()..)
            .take_while(|(k, _)| k.starts_with(prefix))
            .map(|(k, _)| k.clone())
            .collect()
    }
}
