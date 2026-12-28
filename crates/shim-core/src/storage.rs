//! Shared storage + retention policy (SPEC §4, consolidation Pair B).
//!
//! Pure policy helpers shared by `backup-shim` and `archival-shim`:
//! retention cutoff, WAL-expiry-with-base rule (pgBackRest #2258),
//! Hot→Warm→Cold tier lifecycle, SHA-256 record identity.

use std::collections::HashMap;

use units::time;

/// Lifecycle tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum StorageTier {
    Hot,
    Warm,
    Cold,
}

impl StorageTier {
    /// Next colder tier, if any.
    pub fn colder(self) -> Option<Self> {
        match self {
            Self::Hot => Some(Self::Warm),
            Self::Warm => Some(Self::Cold),
            Self::Cold => None,
        }
    }
}

/// Minimal S3 destination descriptor (client construction stays in shims via `blobkit`;
/// this type unifies env naming `BACKUP_*` / `ARCHIVAL_*` → one struct).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct S3Dest {
    pub bucket: String,
    pub region: String,
    pub prefix: String,
    pub force_path_style: bool,
}

impl S3Dest {
    /// Object key for `prefix/filename`, no double slashes.
    pub fn key(&self, filename: &str) -> String {
        let p = self.prefix.trim_matches('/');
        if p.is_empty() {
            filename.to_string()
        } else {
            format!("{p}/{filename}")
        }
    }
}

/// Backup/WAL record for retention decisions.
#[derive(Debug, Clone)]
pub struct RetentionRecord {
    pub name: String,
    /// Seconds since unix epoch.
    pub created_epoch_secs: u64,
    pub is_wal: bool,
    /// For WAL: which base backup it belongs to (base name), if known.
    pub base_name: Option<String>,
    pub tier: StorageTier,
}

/// Cutoff epoch: records older than `now - retention_days` expire.
pub fn retention_cutoff_epoch(now_epoch_secs: u64, retention_days: u32) -> u64 {
    now_epoch_secs.saturating_sub(retention_days as u64 * time::SECS_PER_DAY)
}

/// Decide expiry for base backups + WAL (pgBackRest rule):
/// a WAL segment expires only if its base backup expired.
/// Returns names to delete.
pub fn expired_records(
    records: &[RetentionRecord],
    now_epoch_secs: u64,
    retention_days: u32,
) -> Vec<String> {
    let cutoff = retention_cutoff_epoch(now_epoch_secs, retention_days);
    let expired_bases: std::collections::HashSet<&str> = records
        .iter()
        .filter(|r| !r.is_wal && r.created_epoch_secs < cutoff)
        .map(|r| r.name.as_str())
        .collect();
    records
        .iter()
        .filter(|r| {
            if r.is_wal {
                match &r.base_name {
                    Some(b) => expired_bases.contains(b.as_str()),
                    None => r.created_epoch_secs < cutoff,
                }
            } else {
                r.created_epoch_secs < cutoff
            }
        })
        .map(|r| r.name.clone())
        .collect()
}

/// Tier transition due after `warm_after_days` / `cold_after_days`.
pub fn tier_for_age(age_days: u64, warm_after_days: u64, cold_after_days: u64) -> StorageTier {
    if age_days >= cold_after_days {
        StorageTier::Cold
    } else if age_days >= warm_after_days {
        StorageTier::Warm
    } else {
        StorageTier::Hot
    }
}

/// Count records per tier (for metrics).
pub fn tier_counts(records: &[RetentionRecord]) -> HashMap<StorageTier, usize> {
    let mut m = HashMap::new();
    for r in records {
        *m.entry(r.tier).or_insert(0) += 1;
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn s3_key_joins_prefix() {
        let d = S3Dest {
            bucket: "b".into(),
            region: "us-east-1".into(),
            prefix: "/backups/".into(),
            force_path_style: false,
        };
        assert_eq!(d.key("a.dump"), "backups/a.dump");
    }

    #[test]
    fn wal_kept_while_base_live() {
        let now = 10_000_000;
        let recs = vec![
            RetentionRecord {
                name: "base-1".into(),
                created_epoch_secs: now - 5 * time::SECS_PER_DAY,
                is_wal: false,
                base_name: None,
                tier: StorageTier::Hot,
            },
            RetentionRecord {
                name: "wal-1".into(),
                created_epoch_secs: now - 40 * time::SECS_PER_DAY,
                is_wal: true,
                base_name: Some("base-1".into()),
                tier: StorageTier::Warm,
            },
        ];
        // retention 30d: base live (5d), WAL old but pinned by live base → keep
        assert!(expired_records(&recs, now, 30).is_empty());
    }

    #[test]
    fn wal_expires_with_base() {
        let now = 10_000_000;
        let recs = vec![
            RetentionRecord {
                name: "base-0".into(),
                created_epoch_secs: now - 40 * time::SECS_PER_DAY,
                is_wal: false,
                base_name: None,
                tier: StorageTier::Hot,
            },
            RetentionRecord {
                name: "wal-0".into(),
                created_epoch_secs: now - 39 * time::SECS_PER_DAY,
                is_wal: true,
                base_name: Some("base-0".into()),
                tier: StorageTier::Warm,
            },
        ];
        let mut e = expired_records(&recs, now, 30);
        e.sort();
        assert_eq!(e, vec!["base-0", "wal-0"]);
    }

    #[test]
    fn expired_scales_10k_no_phantoms() {
        // Loop16 E2E: 10k mixed bases/WAL — expired ⊆ known, WAL pinned while base live.
        let now = 20_000_000u64;
        let mut recs = Vec::new();
        for i in 0..5_000u64 {
            recs.push(RetentionRecord {
                name: format!("base-{i}"),
                created_epoch_secs: now - (i % 60) * time::SECS_PER_DAY,
                is_wal: false,
                base_name: None,
                tier: StorageTier::Hot,
            });
            recs.push(RetentionRecord {
                name: format!("wal-{i}"),
                created_epoch_secs: now - 40 * time::SECS_PER_DAY,
                is_wal: true,
                base_name: Some(format!("base-{i}")),
                tier: StorageTier::Warm,
            });
        }
        let expired = expired_records(&recs, now, 30);
        let known: std::collections::HashSet<&str> = recs.iter().map(|r| r.name.as_str()).collect();
        assert!(expired.iter().all(|e| known.contains(e.as_str())));
        // Live bases (age < 30d) pin their WAL: wal-i kept iff base-i kept.
        for i in 0..30u64 {
            assert!(!expired.contains(&format!("base-{i}")));
            assert!(!expired.contains(&format!("wal-{i}")));
        }
    }

    #[test]
    fn tiers_progress_hot_warm_cold() {
        assert_eq!(tier_for_age(1, 7, 30), StorageTier::Hot);
        assert_eq!(tier_for_age(10, 7, 30), StorageTier::Warm);
        assert_eq!(tier_for_age(60, 7, 30), StorageTier::Cold);
        assert_eq!(StorageTier::Hot.colder(), Some(StorageTier::Warm));
        assert_eq!(StorageTier::Cold.colder(), None);
    }
}
