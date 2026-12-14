//! Author: TechnoL0g
//!
//! Light node (`storage.light`, relay or delegate): blocks deeper than the light window are deleted from the cold store with their
//! transaction index. Kept blocks / transactions must read exactly as before, pruned ones must be absent (never a gap
//! handed to a peer), the database must reopen after every step, and a full node must not change at all.

use serde_json::Value;
use sth_core::api::{serve_listener, AppState};
use sth_core::config::Network;
use sth_core::crypto::{transaction_id, KeyPair};
use sth_core::mempool::Mempool;
use sth_core::models::Block;
use sth_core::storage::{ColdOptions, HistoryOptions, Storage, StorageOptions};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

const SIG: &str = "3045022100bfcfed36e8019c760490fd453cc28a2118241907d63c3ed0d3004687907107ff02200d300e64fdf5c5ca358e3266794b12b6b900004084b7fba838ceedcb1364e658";
const KEEP: u64 = 3_000;
const STEP: u64 = 1_000;

fn opts(light_keep: u64) -> StorageOptions {
    StorageOptions { cache_mb: 16, history: HistoryOptions::default(), cold: ColdOptions { light_keep, ..Default::default() }, rebuild: false }
}

fn open(dir: &Path, light_keep: u64) -> Storage {
    let s = Storage::open_full(dir, Network::mainnet(), opts(light_keep)).unwrap();
    // production batches are 4 chunks; 1 024 keeps the chunk starts at 1 + n·1 024 here too
    s.set_cold_tuning(100, 1_024);
    // a huge hot window: only the light floor can make the transaction index move (the forced path)
    s.set_history_window(1_000_000, 100);
    if light_keep > 0 {
        s.set_light_tuning(light_keep, STEP);
    }
    s
}

fn block(h: u64, prev: &str, pk: &str, to: &str) -> Block {
    let txs = if h % 10 == 0 {
        format!(
            r#"{{"version":2,"network":63,"typeGroup":1,"type":0,"nonce":"{}","senderPublicKey":"{pk}","fee":"100000000","amount":"{}","recipientId":"{to}","expiration":0,"signature":"{}","asset":null}}"#,
            h / 10,
            h * 1000,
            "1".repeat(128)
        )
    } else {
        String::new()
    };
    let mut b: Block = serde_json::from_str(&format!(
        r#"{{"id":"{}","version":0,"timestamp":{},"previousBlock":"{prev}","height":{h},"numberOfTransactions":{},"totalAmount":"0","totalFee":"0","reward":"0","payloadLength":0,"payloadHash":"{}","generatorPublicKey":"{pk}","blockSignature":"{SIG}","transactions":[{txs}]}}"#,
        "0".repeat(64),
        h * 8,
        usize::from(h % 10 == 0),
        "9".repeat(64)
    ))
    .unwrap();
    for tx in b.transactions.iter_mut() {
        tx.id = Some(transaction_id(tx).unwrap());
    }
    b.id = Some(if h == 1 { Network::mainnet().genesis_block_id } else { sth_core::crypto::block_id(&b).unwrap() });
    b
}

struct Chain {
    blocks: Vec<Block>,
    pk: String,
    addr: String,
}

impl Chain {
    fn extend(&mut self, s: &Storage, to: u64) {
        let mut prev = self.blocks.last().map(|b| b.id.clone().unwrap()).unwrap_or_else(|| "f".repeat(64));
        for h in self.blocks.len() as u64 + 1..=to {
            let b = block(h, &prev, &self.pk, &self.addr);
            prev = b.id.clone().unwrap();
            s.save_block(&b).unwrap();
            self.blocks.push(b);
        }
        s.flush().unwrap();
    }
}

fn move_cold(s: &Storage) {
    let never = AtomicBool::new(false);
    s.archive_blocks(&never, |_| {}).unwrap();
    s.archive_history(&never, |_| {}).unwrap();
}

/// What the readers return for the heights `from..=tip` (blocks, ids, transactions, both indexes).
fn kept_view(s: &Storage, c: &Chain, from: u64) -> Value {
    let j = |b: &Block| serde_json::to_value(b).unwrap();
    let tip = s.get_last_height().unwrap();
    let by_height: Vec<Value> = (from..=tip).step_by(37).map(|h| s.get_block_by_height(h).unwrap().as_ref().map(j).unwrap()).collect();
    let by_id: Vec<Value> = c.blocks[from as usize - 1..].iter().step_by(41).map(|b| j(&s.get_block_by_id(b.id.as_ref().unwrap()).unwrap().unwrap())).collect();
    let txs: Vec<Value> = s.transaction_index(None, from..=u64::MAX, true).map(|e| serde_json::to_value(s.get_transaction(&e.unwrap().id).unwrap().unwrap()).unwrap()).collect();
    let wallet: Vec<String> = s.transaction_index(Some(&c.addr), from..=u64::MAX, false).map(|e| e.unwrap().id).collect();
    let range: Vec<u64> = s.get_blocks_from(from, 5).unwrap().iter().map(|b| b.height).collect();
    serde_json::json!({ "byHeight": by_height, "byId": by_id, "txs": txs, "wallet": wallet, "range": range, "last": j(&s.get_last_block().unwrap().unwrap()) })
}

fn assert_pruned(s: &Storage, c: &Chain, below: u64) {
    assert_eq!(s.pruned_below(), below);
    assert_eq!(s.node_type(), "light");
    for h in [1, 2, 10, below / 2, below - 1] {
        assert!(s.get_block_by_height(h).unwrap().is_none(), "block {h} must be pruned");
        let b = &c.blocks[h as usize - 1];
        assert!(s.get_block_by_id(b.id.as_ref().unwrap()).unwrap().is_none(), "block id {h} must be pruned");
    }
    let old_tx = c.blocks[(below / 20 * 10) as usize - 1].transactions[0].id.clone().unwrap();
    assert!(s.get_transaction(&old_tx).unwrap().is_none(), "transaction of a pruned block");
    assert!(s.transaction_index(None, 0..=below - 1, true).next().is_none(), "no index entries below the floor");
    assert!(s.transaction_index(Some(&c.addr), 0..=below - 1, true).next().is_none());
    assert!(s.get_blocks_from(1, 5).unwrap().is_empty(), "never a gap to a peer");
    assert!(s.get_blocks_from(below - 1, 5).unwrap().is_empty());
    let e = s.audit_all(|_| {}).unwrap_err().to_string();
    assert!(e.contains("light node") && e.contains(&below.to_string()), "{e}");
    assert!(s.audit_wallet(&c.addr).is_err());
    assert!(sth_core::snapshot::dump(s, &std::env::temp_dir(), None, None).is_err());
    assert_eq!(s.history_status().unwrap().pruned_txs, s.light_status().pruned_txs);
}

fn files(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir.join("cold")).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

async fn status(storage: Arc<Storage>) -> Value {
    let mempool = Arc::new(Mempool::new(storage.clone(), vec![], 100));
    let state = Arc::new(AppState::new(storage, mempool, vec![]));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { serve_listener(state, listener).await.unwrap() });
    let v: Value = reqwest::get(format!("{base}/api/node/status")).await.unwrap().json().await.unwrap();
    server.abort();
    let _ = server.await;
    v
}

async fn release(s: Arc<Storage>) {
    let mut s = Some(s);
    for _ in 0..200 {
        match Arc::try_unwrap(s.take().unwrap()) {
            Ok(storage) => return storage.flush().unwrap(),
            Err(again) => s = Some(again),
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("storage still shared");
}

#[tokio::test]
async fn light_node_prunes_history_and_keeps_everything_recent_identical() {
    let dir = tempfile::tempdir().unwrap();
    let kp = KeyPair::from_passphrase("light sender").unwrap();
    let mut c = Chain { blocks: Vec::new(), pk: kp.public_key_hex(), addr: kp.address(63).unwrap() };

    // full node: same data, light mode off — nothing is ever deleted
    let full_view = {
        let s = open(dir.path(), 0);
        c.extend(&s, 8_000);
        move_cold(&s);
        assert!(!s.light_due());
        assert_eq!(s.light_prune().unwrap(), 0);
        assert_eq!((s.pruned_below(), s.node_type()), (0, "full"));
        assert_eq!(s.get_blocks_from(1, 3).unwrap().iter().map(|b| b.height).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert_eq!(s.history_status().unwrap().copied_height, 0, "huge hot window: nothing moved on a full node");
        let st = Arc::new(s);
        assert_eq!(status(st.clone()).await["data"]["nodeType"], "full");
        release(st).await;
        let s = open(dir.path(), 0);
        let v = kept_view(&s, &c, 4_097);
        drop(s);
        v
    };

    // light: the forced index move reaches the floor, then one prune drops whole chunks below it
    {
        let s = open(dir.path(), KEEP);
        assert!(s.history_due(), "light floor is far above the index cursor");
        move_cold(&s);
        assert_eq!(s.history_status().unwrap().copied_height, 8_000 - KEEP - 1);
        assert!(s.light_due());
        assert_eq!(s.light_prune().unwrap(), 4_096, "chunk-aligned: chunk 4 097..5 120 holds the floor 5 000");
        assert!(!s.light_due(), "next prune only after another step");
        assert_pruned(&s, &c, 4_097);
        assert_eq!(kept_view(&s, &c, 4_097), full_view, "kept history reads exactly as on the full node");
        assert_eq!(s.light_status().pruned_txs, 409);

        // round snapshots below the floor go too (kept from two rounds before the first kept block's round)
        let n = u64::from(s.network().milestone(4_097).active_delegates);
        let keep_round = sth_core::delegate::round::round_info(4_097, n).round - 2;
        let rank = vec![sth_core::storage::DelegateRank { public_key: c.pk.clone(), votes: 1 }];
        for r in 1..=keep_round + 50 {
            s.save_round(r, &rank).unwrap();
        }
        let before = s.cold_status().unwrap();
        assert_eq!(s.light_prune_state().unwrap(), keep_round - 1);
        assert_eq!(s.light_prune_state().unwrap(), 0, "nothing left below the floor");
        assert!(s.get_round(keep_round - 1).unwrap().is_none() && s.get_round(1).unwrap().is_none());
        assert_eq!(s.get_round(keep_round).unwrap().unwrap()[0].public_key, c.pk);
        assert!(s.get_round(keep_round + 50).unwrap().is_some());
        assert!(before.blocks > 0 && s.cold_status().unwrap().blocks == before.blocks);
        let f = files(dir.path());
        assert!(!f.contains(&"blocks.zst".to_string()) && !f.contains(&"txs.dat".to_string()), "{f:?}");
        assert!(f.iter().any(|n| n.starts_with("blocks-") && n.ends_with(".zst")), "{f:?}");
        let st = Arc::new(s);
        let v = status(st.clone()).await;
        assert_eq!((v["data"]["nodeType"].as_str(), v["data"]["light"]["prunedBelow"].as_u64()), (Some("light"), Some(4_097)));
        release(st).await;
    }

    // reopen; a stray file of an unfinished prune is swept; the chain grows and is pruned a second time
    {
        std::fs::write(dir.path().join("cold").join("blocks-99999999.zst"), b"crash leftover").unwrap();
        let s = open(dir.path(), KEEP);
        assert!(!dir.path().join("cold").join("blocks-99999999.zst").exists());
        assert_pruned(&s, &c, 4_097);
        assert_eq!(kept_view(&s, &c, 4_097), full_view, "after reopen");
        c.extend(&s, 10_500);
        move_cold(&s);
        let expect = kept_view(&s, &c, 7_169);
        assert_eq!(s.light_prune().unwrap(), 3_072);
        assert_pruned(&s, &c, 7_169);
        assert_eq!(kept_view(&s, &c, 7_169), expect, "second generation");
        let hist = s.history_status().unwrap();
        assert_eq!(hist.cold_txs + hist.pruned_txs + hist.hot_txs, hist.total_txs);
    }

    // light mode switched off: the pruned database keeps working, nothing more is deleted, node type stays light
    {
        let s = open(dir.path(), 0);
        assert_eq!((s.node_type(), s.light_prune().unwrap()), ("light", 0));
        s.save_round(1, &[sth_core::storage::DelegateRank { public_key: c.pk.clone(), votes: 1 }]).unwrap();
        assert_eq!(s.light_prune_state().unwrap(), 0, "mode off: rounds are never deleted");
        assert!(s.get_round(1).unwrap().is_some());
        assert_pruned(&s, &c, 7_169);
        c.extend(&s, 11_000);
        move_cold(&s);
        assert!(s.get_block_by_height(11_000).unwrap().is_some());
        assert!(s.get_block_by_height(7_169).unwrap().is_some());

        // peers see the light marker and get nothing (not a gap) below the floor
        let s = Arc::new(s);
        let mempool = Arc::new(sth_core::mempool::Mempool::new(s.clone(), vec![], 10));
        let table = Arc::new(sth_core::p2p_legacy::PeerTable::new(4001, Vec::<String>::new()));
        let server = sth_core::p2p_legacy::LegacyServer::new(s.clone(), mempool, table, false);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let task = tokio::spawn(server.serve(addr));
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let mut peer = sth_core::p2p_legacy::LegacyPeer::connect(&format!("ws://{addr}/"), 0, std::time::Duration::from_secs(5)).await.unwrap();
        let config = peer.get_status().await.unwrap().config.unwrap();
        assert!(config.plugins.contains_key(sth_core::p2p_legacy::CORE_LIGHT_PLUGIN));
        assert!(peer.get_blocks(0, 10).await.unwrap().is_empty(), "below the floor: empty, never a gap");
        assert_eq!(peer.get_blocks(7_168, 3).await.unwrap().iter().map(|b| b.height).collect::<Vec<_>>(), vec![7_169, 7_170, 7_171]);
        drop(peer);
        task.abort();
        let _ = task.await;
        release(s).await;
    }
}

#[test]
fn light_config_is_off_by_default_and_validated() {
    use sth_core::node_config::NodeConfig;
    let cfg = NodeConfig::default();
    assert!(!cfg.storage.light && !cfg.light_enabled());
    assert_eq!(cfg.light_keep_blocks(), 1_000_000);
    assert_eq!(cfg.storage_options(false).cold.light_keep, 0);
    let yaml = NodeConfig::default_yaml();
    assert!(yaml.contains("storage:\n  light: false\n  light_keep_blocks: 1000000"), "{yaml}");
    assert!(!yaml.contains("delegate.light") && !yaml.contains("\n  light: null"), "old alias is not written");

    // relay (forging off) + light: the mode does not depend on the delegate section
    let relay = NodeConfig::parse("storage:\n  light: true\n").unwrap();
    assert!(!relay.delegate.enabled && relay.light_enabled());
    relay.validate().unwrap();
    assert_eq!(relay.storage_options(false).cold.light_keep, 1_000_000);
    let mut bad = relay.clone();
    bad.storage.light_keep_blocks = 5_000;
    assert!(bad.validate().unwrap_err().to_string().contains("storage.light_keep_blocks"));
    let mut bad = relay.clone();
    bad.cold_blocks.enabled = false;
    assert!(bad.validate().unwrap_err().to_string().contains("cold_blocks.enabled"));

    // the 0.29.0 keys keep working
    let old = NodeConfig::parse("delegate:\n  light: true\n  light_keep_blocks: 200000\n").unwrap();
    old.validate().unwrap();
    assert_eq!((old.light_enabled(), old.light_keep_blocks()), (true, 200_000));
    assert_eq!(old.storage_options(false).cold.light_keep, 200_000);
    let same = NodeConfig::parse("storage:\n  light: true\ndelegate:\n  light: true\n").unwrap();
    same.validate().unwrap();
    // both keys with different values: refused
    let e = NodeConfig::parse("storage:\n  light: true\ndelegate:\n  light: false\n").unwrap_err().to_string();
    assert!(e.contains("delegate.light") && e.contains("storage.light"), "{e}");
    let e = NodeConfig::parse("storage:\n  light_keep_blocks: 300000\ndelegate:\n  light_keep_blocks: 200000\n").unwrap_err().to_string();
    assert!(e.contains("light_keep_blocks"), "{e}");
}

/// SHIP-35 certificates: every node keeps only `FINALITY_KEEP` below the latest one, deleted in batches.
#[test]
fn old_finality_certificates_are_deleted_in_batches_on_every_node() {
    use sth_core::storage::{FinalityCert, FINALITY_KEEP};
    let dir = tempfile::tempdir().unwrap();
    let s = open(dir.path(), 0);
    let cert = |h: u64| FinalityCert { height: h, block_id: format!("{h:064}"), votes: [("k".to_string(), "s".to_string())].into() };
    assert_eq!(s.prune_finality_certs().unwrap(), 0, "no certificates");
    for h in 1..=FINALITY_KEEP + 500 {
        s.put_finality_cert(&cert(h)).unwrap();
    }
    assert_eq!(s.prune_finality_certs().unwrap(), 0, "fewer than one step due: left for the next batch");
    for h in FINALITY_KEEP + 501..=FINALITY_KEEP + 25_000 {
        s.put_finality_cert(&cert(h)).unwrap();
    }
    let latest = FINALITY_KEEP + 25_000;
    assert_eq!(s.prune_finality_certs().unwrap(), 24_999, "several sled batches in one run");
    assert_eq!(s.prune_finality_certs().unwrap(), 0);
    assert!(s.finality_cert(latest - FINALITY_KEEP - 1).unwrap().is_none());
    assert_eq!(s.finality_cert(latest - FINALITY_KEEP).unwrap().unwrap().height, latest - FINALITY_KEEP);
    assert_eq!(s.latest_finality_cert().unwrap().unwrap().height, latest, "the latest one is never touched");
    assert!(s.cold_status().unwrap().enabled);
}
