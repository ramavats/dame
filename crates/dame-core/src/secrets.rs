use std::collections::HashMap;
use std::sync::Mutex;

/// Whether a secret will still be there after the process exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Persistence {
    Persistent,
    MemoryOnly,
}

/// Holds custom request headers. Calls may block and run off the async threads.
pub trait SecretStore: Send + Sync + 'static {
    fn put(&self, id: &str, value: &str) -> Persistence;
    fn get(&self, id: &str) -> Option<String>;
    fn delete(&self, id: &str);
}

#[derive(Default)]
pub struct MemorySecretStore(Mutex<HashMap<String, String>>);

impl SecretStore for MemorySecretStore {
    fn put(&self, id: &str, value: &str) -> Persistence {
        self.0.lock().unwrap().insert(id.into(), value.into());
        Persistence::MemoryOnly
    }
    fn get(&self, id: &str) -> Option<String> {
        self.0.lock().unwrap().get(id).cloned()
    }
    fn delete(&self, id: &str) {
        self.0.lock().unwrap().remove(id);
    }
}

/// OS credential store, falling back to memory where there is none.
#[derive(Default)]
pub struct OsSecretStore {
    fallback: MemorySecretStore,
}

impl OsSecretStore {
    fn entry(id: &str) -> keyring::Result<keyring::Entry> {
        keyring::Entry::new("dame", id)
    }
}

impl SecretStore for OsSecretStore {
    fn put(&self, id: &str, value: &str) -> Persistence {
        // As bytes, because Windows stores text as UTF-16 and allows only 2560 bytes.
        match Self::entry(id).and_then(|e| e.set_secret(value.as_bytes())) {
            Ok(()) => Persistence::Persistent,
            Err(e) => {
                tracing::warn!(error = %e, "credential store unavailable; keeping headers in memory");
                self.fallback.put(id, value)
            }
        }
    }
    fn get(&self, id: &str) -> Option<String> {
        self.fallback.get(id).or_else(|| {
            let bytes = Self::entry(id).and_then(|e| e.get_secret()).ok()?;
            String::from_utf8(bytes).ok()
        })
    }
    fn delete(&self, id: &str) {
        self.fallback.delete(id);
        match Self::entry(id).and_then(|e| e.delete_credential()) {
            Ok(()) | Err(keyring::Error::NoEntry) => {}
            Err(e) => tracing::debug!(error = %e, "could not delete stored headers"),
        }
    }
}
