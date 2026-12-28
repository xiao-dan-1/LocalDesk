use crate::{FfiError, FfiKnownHostEntry};
use localdesk_session::KnownHostStore;
use localdesk_transport::{KnownHostEntry, KnownHosts};
use std::collections::BTreeMap;

#[uniffi::export(callback_interface)]
pub trait FfiKnownHostStore: Send + Sync {
    fn load(&self) -> Result<Vec<FfiKnownHostEntry>, FfiError>;
    fn save(&self, entries: Vec<FfiKnownHostEntry>) -> Result<(), FfiError>;
}

pub(crate) struct Store(pub Box<dyn FfiKnownHostStore>);

fn store_error(e: impl std::fmt::Display) -> FfiError {
    FfiError::KnownHostStore(e.to_string())
}

impl KnownHostStore for Store {
    fn load(&self) -> anyhow::Result<Option<KnownHosts>> {
        let mut entries = BTreeMap::new();
        for e in self.0.load().map_err(store_error)? {
            let host = KnownHostEntry {
                fingerprint: e.fingerprint,
                token: e.token,
                alias: e.alias,
            };
            if entries.insert(e.address, host).is_some() {
                return Err(store_error("duplicate host address").into());
            }
        }
        if entries.is_empty() {
            return Ok(None);
        }
        Ok(Some(
            KnownHosts::from_entries("", entries).map_err(store_error)?,
        ))
    }
    fn save(&self, hosts: &KnownHosts) -> anyhow::Result<()> {
        let validated =
            KnownHosts::from_entries("", hosts.entries().clone()).map_err(store_error)?;
        let entries = validated
            .entries()
            .iter()
            .map(|(addr, e)| FfiKnownHostEntry {
                address: addr.clone(),
                fingerprint: e.fingerprint.clone(),
                token: e.token.clone(),
                alias: e.alias.clone(),
            })
            .collect();
        self.0.save(entries).map_err(store_error)?;
        Ok(())
    }
}
