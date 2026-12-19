//! Atomic TLS bundle swap + encryption key-version retention (SPEC §7).
//!
//! - [`CertBundleStore`]: `ArcSwap`-style pointer swap via `RwLock<Arc<…>>`
//!   (Rust equiv of Node `setSecureContext`); old connections keep old `Arc`.
//! - [`KeyRing`]: envelope-DEK rotation keeps N-1 keys for decrypt.

use std::sync::Arc;

use parking_lot::RwLock;

/// PEM bundle + fingerprint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CertBundle {
    pub cert_pem: String,
    pub key_pem: String,
    pub fingerprint: String,
    pub version: u64,
}

/// Zero-downtime store: swap pointer, never mutate in place.
#[derive(Debug, Default)]
pub struct CertBundleStore {
    inner: RwLock<Option<Arc<CertBundle>>>,
}

impl CertBundleStore {
    pub fn new() -> Self {
        Self {
            inner: RwLock::new(None),
        }
    }

    /// Atomically install new bundle; returns previous (old conns keep it).
    pub fn swap(&self, next: CertBundle) -> Option<Arc<CertBundle>> {
        self.inner.write().replace(Arc::new(next))
    }

    /// Current bundle for new connections.
    pub fn current(&self) -> Option<Arc<CertBundle>> {
        self.inner.read().clone()
    }

    /// True when fingerprint differs (i.e. real rotation, not rewrite).
    pub fn is_rotation(current: Option<&CertBundle>, next_fp: &str) -> bool {
        match current {
            None => true,
            Some(c) => c.fingerprint != next_fp,
        }
    }
}

/// Encryption key ring: `current` encrypts, all versions decrypt.
#[derive(Debug, Default)]
pub struct KeyRing {
    keys: Vec<(String, Vec<u8>)>,
}

impl KeyRing {
    /// Add new key version (new writes use last).
    pub fn rotate(&mut self, key_id: String, raw: Vec<u8>) {
        if let Some(pos) = self.keys.iter().position(|(id, _)| id == &key_id) {
            self.keys.remove(pos);
        }
        self.keys.push((key_id, raw));
    }

    /// Key for new encryptions.
    pub fn current(&self) -> Option<(&str, &[u8])> {
        self.keys.last().map(|(id, k)| (id.as_str(), k.as_slice()))
    }

    /// Lookup any retained version for decrypt.
    pub fn get(&self, key_id: &str) -> Option<&[u8]> {
        self.keys
            .iter()
            .find(|(id, _)| id == key_id)
            .map(|(_, k)| k.as_slice())
    }

    /// Prune to newest `keep` versions (keep ≥ 1).
    pub fn prune(&mut self, keep: usize) {
        let keep = keep.max(1);
        if self.keys.len() > keep {
            let drop = self.keys.len() - keep;
            self.keys.drain(..drop);
        }
    }

    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swap_keeps_old_arc() {
        let s = CertBundleStore::new();
        assert!(s.current().is_none());
        let b1 = CertBundle {
            cert_pem: "c1".into(),
            key_pem: "k1".into(),
            fingerprint: "fp1".into(),
            version: 1,
        };
        assert!(s.swap(b1).is_none());
        let cur = s.current().unwrap();
        assert_eq!(cur.version, 1);
        let b2 = CertBundle {
            cert_pem: "c2".into(),
            key_pem: "k2".into(),
            fingerprint: "fp2".into(),
            version: 2,
        };
        let old = s.swap(b2).unwrap();
        assert_eq!(old.version, 1); // old conns keep Arc
        assert_eq!(s.current().unwrap().version, 2);
        assert!(CertBundleStore::is_rotation(Some(&old), "fp2"));
        assert!(!CertBundleStore::is_rotation(
            Some(&s.current().unwrap()),
            "fp2"
        ));
    }

    #[test]
    fn keyring_decrypts_old_versions() {
        let mut r = KeyRing::default();
        r.rotate("k1".into(), vec![1, 2, 3]);
        r.rotate("k2".into(), vec![4, 5, 6]);
        assert_eq!(r.current().unwrap().0, "k2");
        assert_eq!(r.get("k1").unwrap(), &[1, 2, 3]);
        r.prune(1);
        assert_eq!(r.len(), 1);
        assert!(r.get("k2").is_some());
    }
}
