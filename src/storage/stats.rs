//! Author: TechnoL0g
//!
//! `sth-core db-stats` — what takes the space in the main sled database: records and bytes per key prefix
//! (read-only scan of every tree; run with the node stopped, sled holds an exclusive lock).

use super::*;

/// One key prefix (`w:`, `rd:`, …) or a `meta:` key of one tree.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PrefixStat {
    pub tree: String,
    pub prefix: String,
    pub what: &'static str,
    pub records: u64,
    pub key_bytes: u64,
    pub value_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DbStats {
    /// sled's own figure for its files (includes free space it has not reclaimed yet).
    pub file_bytes: u64,
    /// Keys + values as stored by the application, before sled's compression.
    pub data_bytes: u64,
    pub records: u64,
    /// Largest first.
    pub prefixes: Vec<PrefixStat>,
}

fn describe(prefix: &str) -> &'static str {
    match prefix {
        "b:" => "blocks (hot, newest ~1 100)",
        "bid:" => "block id → height (hot)",
        "t:" => "transactions (hot window)",
        "tl:" => "transaction list (hot window)",
        "wt:" => "wallet transactions (hot window)",
        "w:" => "wallets",
        "wp:" => "public key → address",
        "wu:" => "delegate username → address",
        "lk:" => "HTLC locks",
        "rd:" => "round snapshots (active delegates per round)",
        "ms:" => "missed slots per delegate (totals)",
        "mb:" => "missed slots per height",
        "ab:" => "iroh address book",
        "undo:" => "undo records (rollback window)",
        "dv:" => "delegate vote weights",
        "en:" | "eo:" | "mk:" => "smartObjects / market",
        "tk:" | "tks:" => "tokens",
        "to:" | "tob:" | "tos:" => "token orders",
        "tt:" => "token trades",
        "pqc:" | "pqk:" => "Quantum Shield / PQ keys",
        "nfc:" | "nf:" | "nfw:" | "nfn:" | "nfb:" | "nfo:" | "nfs:" | "nfh:" | "nfm:" => "NFT (SHIP-26)",
        "fc:" => "finality certificates (SHIP-35)",
        "eq:" => "proven double votes (SHIP-35)",
        p if p.starts_with("meta:") => "metadata",
        _ => "",
    }
}

/// `w:` / `rd:` / `undo:`… — the bytes up to the first `:` (whole key for `meta:*`, `(other)` without a prefix).
fn prefix_of(key: &[u8]) -> String {
    if key.starts_with(b"meta:") {
        return String::from_utf8_lossy(key).into_owned();
    }
    match key.iter().take(8).position(|b| *b == b':') {
        Some(i) if key[..i].iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_') => String::from_utf8_lossy(&key[..=i]).into_owned(),
        _ => "(other)".into(),
    }
}

impl Storage {
    pub fn db_stats(&self, mut progress: impl FnMut(u64)) -> Result<DbStats> {
        let mut map: std::collections::BTreeMap<(String, String), PrefixStat> = Default::default();
        let mut records = 0u64;
        for name in self.db.tree_names() {
            let tree_name = String::from_utf8_lossy(&name).into_owned();
            for item in self.db.open_tree(&name)?.iter() {
                let (k, v) = item?;
                let prefix = prefix_of(&k);
                let e = map.entry((tree_name.clone(), prefix.clone())).or_insert_with(|| PrefixStat { tree: tree_name.clone(), what: describe(&prefix), prefix, records: 0, key_bytes: 0, value_bytes: 0 });
                (e.records, e.key_bytes, e.value_bytes) = (e.records + 1, e.key_bytes + k.len() as u64, e.value_bytes + v.len() as u64);
                records += 1;
                if records % 1_000_000 == 0 {
                    progress(records);
                }
            }
        }
        let mut prefixes: Vec<PrefixStat> = map.into_values().collect();
        prefixes.sort_by_key(|p| std::cmp::Reverse(p.key_bytes + p.value_bytes));
        Ok(DbStats { file_bytes: self.db.size_on_disk()?, data_bytes: prefixes.iter().map(|p| p.key_bytes + p.value_bytes).sum(), records, prefixes })
    }
}

#[cfg(test)]
mod tests {
    use super::prefix_of;

    #[test]
    fn prefixes() {
        assert_eq!(prefix_of(b"rd:\x00\x00\x00\x00\x00\x00\x00\x01"), "rd:");
        assert_eq!(prefix_of(b"undo:\x01"), "undo:");
        assert_eq!(prefix_of(b"meta:last_height"), "meta:last_height");
        assert_eq!(prefix_of(b"\x00\x01:x"), "(other)");
        assert_eq!(prefix_of(b"averyverylongkey:"), "(other)");
    }
}
