//! Lists published for the mainnet operators (github `smartholdem/data`), fetched once at node start and merged into
//! the in-memory configuration only (never written to `node.yaml`): iroh EndpointIds → `p2p.iroh.bootstrap`,
//! fraud wallets → `mempool.antispam.deny_wallets`. Any failure = a warning, the node starts with its own config.

use crate::node_config::NodeConfig;
use std::collections::HashSet;
use std::time::Duration;

pub const DEFAULT_IROH_IDS_URL: &str = "https://raw.githubusercontent.com/smartholdem/data/main/mainnet/ids.json";
pub const DEFAULT_DENY_WALLETS_URL: &str = "https://raw.githubusercontent.com/smartholdem/data/main/mainnet/n.json";

const MAX_BODY: usize = 1024 * 1024;
const MAX_IDS: usize = 500;
const MAX_WALLETS: usize = 10_000;

/// Remote ids first (the head of the published list = bootstrap nodes), then the configured ones; one entry per
/// EndpointId (hex and z-base-32 spellings are the same node; a configured `id@ip:port` pin wins over a bare remote id).
pub fn merge_bootstrap(configured: &[String], remote: &[String]) -> Vec<String> {
    let key = |s: &str| crate::p2p_iroh::addrbook::parse_bootstrap(s).ok().map(|(id, _)| id);
    let pinned: Vec<_> = configured.iter().filter(|s| s.contains('@')).filter_map(|s| key(s).map(|k| (k, s.clone()))).collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for s in remote.iter().take(MAX_IDS) {
        match key(s) {
            Some(k) if seen.insert(k) => out.push(pinned.iter().find(|(p, _)| *p == k).map(|(_, s)| s.clone()).unwrap_or_else(|| s.trim().to_string())),
            Some(_) => {}
            None => tracing::warn!(entry = %s, "remote iroh id list: invalid EndpointId skipped"),
        }
    }
    for s in configured {
        match key(s) {
            Some(k) if !seen.insert(k) => {}
            // invalid configured entries are kept: start_iroh reports them as a config error, as before
            _ => out.push(s.clone()),
        }
    }
    out
}

/// Configured wallets + valid remote ones, no duplicates.
pub fn merge_deny_wallets(configured: &[String], remote: &[String], network_byte: u8) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for a in configured {
        if seen.insert(a.trim().to_string()) {
            out.push(a.trim().to_string());
        }
    }
    for a in remote.iter().take(MAX_WALLETS) {
        let a = a.trim();
        if !crate::crypto::validate_address(a, network_byte) {
            tracing::warn!(entry = %a, "remote deny wallet list: invalid address skipped");
        } else if seen.insert(a.to_string()) {
            out.push(a.to_string());
        }
    }
    out
}

async fn fetch_list(client: &reqwest::Client, url: &str) -> Result<Vec<String>, String> {
    let resp = client.get(url).send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status()));
    }
    let body = resp.bytes().await.map_err(|e| e.to_string())?;
    if body.len() > MAX_BODY {
        return Err(format!("response too large ({} bytes)", body.len()));
    }
    serde_json::from_slice::<Vec<String>>(&body).map_err(|e| format!("not a JSON array of strings: {e}"))
}

/// Fetches both lists (in parallel) and merges them into `cfg` in memory.
pub async fn apply(cfg: &mut NodeConfig, network_byte: u8) {
    let rl = cfg.remote_lists.clone();
    if !rl.enabled {
        return;
    }
    let client = match reqwest::Client::builder().timeout(Duration::from_secs(rl.timeout_secs.max(1))).user_agent(concat!("sth-core/", env!("CARGO_PKG_VERSION"))).build() {
        Ok(c) => c,
        Err(e) => return tracing::warn!(error = %e, "remote lists: cannot build the HTTP client"),
    };
    let ids_url = rl.iroh_ids_url.trim();
    let deny_url = rl.deny_wallets_url.trim();
    let want_ids = cfg.p2p.iroh.enabled && !ids_url.is_empty();
    let (ids, deny) = tokio::join!(
        async { if want_ids { Some(fetch_list(&client, ids_url).await) } else { None } },
        async { if deny_url.is_empty() { None } else { Some(fetch_list(&client, deny_url).await) } },
    );
    match ids {
        Some(Ok(list)) => {
            let before = cfg.p2p.iroh.bootstrap.len();
            cfg.p2p.iroh.bootstrap = merge_bootstrap(&cfg.p2p.iroh.bootstrap, &list);
            tracing::info!(fetched = list.len(), added = cfg.p2p.iroh.bootstrap.len().saturating_sub(before), total = cfg.p2p.iroh.bootstrap.len(), "remote iroh node ids merged into p2p.iroh.bootstrap (memory only)");
        }
        Some(Err(e)) => tracing::warn!(url = ids_url, error = %e, "remote iroh node ids not loaded — using p2p.iroh.bootstrap from the config"),
        None => {}
    }
    match deny {
        Some(Ok(list)) => {
            let before = cfg.mempool.antispam.deny_wallets.len();
            cfg.mempool.antispam.deny_wallets = merge_deny_wallets(&cfg.mempool.antispam.deny_wallets, &list, network_byte);
            let total = cfg.mempool.antispam.deny_wallets.len();
            tracing::info!(fetched = list.len(), added = total.saturating_sub(before), total, "remote fraud wallets merged into mempool.antispam.deny_wallets (memory only)");
        }
        Some(Err(e)) => tracing::warn!(url = deny_url, error = %e, "remote fraud wallet list not loaded — using mempool.antispam.deny_wallets from the config"),
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "f40f12f584949b8d7442a73d5913499bc1ba6ea23c9494689ec7f2e2c419a1fc";
    const B: &str = "d8c32e15974a4197f16d61b7cc03e4be4338cde2deca6310589584adbc465bf6";
    const C: &str = "0067447a212deb45f54501ce33ddbfa3aa7da27e0c0061596ee8445d1ebf98b1";

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn bootstrap_remote_first_without_duplicates() {
        let pin = format!("{B}@1.2.3.4:4004");
        let out = merge_bootstrap(&v(&[&pin, C]), &v(&[A, B, A, "garbage", &format!(" {B} ")]));
        assert_eq!(out, v(&[A, &pin, C]));
    }

    #[test]
    fn deny_wallets_merged_validated_deduplicated() {
        let w1 = "SQ9RsWGzPxU5GuYgw9vuLmJoFdMzsLvKci";
        let w2 = "SWDEQ3sASZAE1rUkB3zsqSJA4UXEiuNenn";
        let out = merge_deny_wallets(&v(&[w1]), &v(&[w1, w2, w2, "Sbad", ""]), 63);
        assert_eq!(out, v(&[w1, w2]));
    }

    #[tokio::test]
    #[ignore = "needs internet (github)"]
    async fn live_lists_are_merged() {
        let mut cfg = NodeConfig::default();
        let (b, d) = (cfg.p2p.iroh.bootstrap.len(), cfg.mempool.antispam.deny_wallets.len());
        apply(&mut cfg, 63).await;
        assert!(cfg.p2p.iroh.bootstrap.len() > b && cfg.mempool.antispam.deny_wallets.len() > d);
        assert_eq!(cfg.p2p.iroh.bootstrap[0], A);
    }
}
