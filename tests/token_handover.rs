//! Author: TechnoL0g
//! Ticker handover vs token registry (milestone `tokenHandoverFix`, mainnet 12 950 000) and the forger's recovery from
//! a pool transaction that is only invalid inside the block.

use sth_core::config::{Network, MAINNET_EXCEPTIONS_JSON, MAINNET_GENESIS_GZ, MAINNET_MILESTONES_JSON, MAINNET_NETWORK_JSON};
use sth_core::crypto::{serialize_transaction, sha256, sign_schnorr_legacy, transaction_id, transaction_signing_hash, KeyPair, SerializeOptions};
use sth_core::delegate::block_builder::{forge_and_apply, forge_block};
use sth_core::delegate::round::slot_start;
use sth_core::genesis::mainnet_block;
use sth_core::mempool::Mempool;
use sth_core::models::{sobj, token, Block, Transaction};
use sth_core::storage::Storage;
use sth_core::sync::{apply_blocks, ChainTip};
use serde_json::{json, Value};
use std::sync::Arc;

const INIT_FEE: u64 = 500_000_000_000;
const FUNDS: i64 = 1_000_000_000_000_000;

/// mainnet rules with sObjects v2 + tokens from genesis; `fix` = milestone `tokenHandoverFix`
fn network(fix: bool) -> Network {
    let mut list: Vec<Value> = serde_json::from_str(MAINNET_MILESTONES_JSON).unwrap();
    for (k, v) in [("aip36", json!(true)), ("tokens", json!(true)), ("sobjV2", json!(true)), ("tokenHandoverFix", json!(fix))] {
        list[0][k] = v;
    }
    for m in list.iter_mut().skip(1) {
        m.as_object_mut().unwrap().remove("tokenHandoverFix");
    }
    Network::from_json(MAINNET_NETWORK_JSON, &serde_json::to_string(&list).unwrap(), MAINNET_EXCEPTIONS_JSON, MAINNET_GENESIS_GZ).unwrap()
}

fn tx(keys: &KeyPair, nonce: u64, body: Value) -> Transaction {
    let mut v = json!({ "version": 2, "network": 63, "typeGroup": 1, "nonce": nonce.to_string(), "senderPublicKey": keys.public_key_hex(), "amount": "0", "expiration": 0 });
    v.as_object_mut().unwrap().extend(body.as_object().unwrap().clone());
    serde_json::from_value(v).unwrap()
}
fn sign2(mut t: Transaction, keys: &KeyPair, second: Option<&KeyPair>) -> Transaction {
    let h = transaction_signing_hash(&t).unwrap();
    t.signature = Some(sign_schnorr_legacy(&h, keys.private_key()).unwrap());
    if let Some(s) = second {
        let opts = SerializeOptions { exclude_signature: false, exclude_second_signature: true, exclude_multi_signature: false };
        let h2 = sha256(&serialize_transaction(&t, opts, Network::mainnet_ref()).unwrap());
        t.second_signature = Some(sign_schnorr_legacy(&h2, s.private_key()).unwrap());
    }
    t.id = Some(transaction_id(&t).unwrap());
    t
}
fn sign(t: Transaction, keys: &KeyPair) -> Transaction {
    sign2(t, keys, None)
}
fn ticker(keys: &KeyPair, nonce: u64, name: &str, data: &str) -> Transaction {
    sign(tx(keys, nonce, json!({ "typeGroup": 2, "type": 6, "fee": sobj::FEE_REGISTER.to_string(), "asset": { "type": 5, "subType": 0, "action": 0, "data": { "name": name, "ntfryData": data } } })), keys)
}
fn sobj_action(keys: &KeyPair, nonce: u64, action: u8, fee: u64, reg: &str, extra: Value) -> Transaction {
    let mut asset = json!({ "type": 5, "subType": 0, "action": action, "registrationId": reg, "data": {} });
    asset.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    sign(tx(keys, nonce, json!({ "typeGroup": 2, "type": 6, "fee": fee.to_string(), "asset": asset })), keys)
}
fn init_raw(keys: &KeyPair, nonce: u64, asset: Value) -> Transaction {
    sign(tx(keys, nonce, json!({ "typeGroup": 3, "type": token::INIT, "fee": INIT_FEE.to_string(), "asset": { "token": asset } })), keys)
}

struct Chain {
    network: Network,
    storage: Arc<Storage>,
    forger: KeyPair,
    tip_block: Block,
    tip: ChainTip,
    slot: u64,
    blocks: Vec<Block>,
}
impl Chain {
    fn new(network: Network) -> Self {
        let storage = Arc::new(Storage::temporary(network.clone()).unwrap());
        sth_core::genesis::ensure_genesis(&storage, &network).unwrap();
        let genesis = mainnet_block().unwrap();
        Self { network, storage, forger: KeyPair::from_passphrase("forger").unwrap(), tip_block: genesis.clone(), tip: ChainTip { height: 1, id: genesis.id.clone() }, slot: 1, blocks: Vec::new() }
    }
    fn fund(&self, keys: &[&KeyPair]) {
        for k in keys {
            self.storage.update_wallet_state(&k.address(63).unwrap(), FUNDS, 0).unwrap();
        }
    }
    fn try_block(&mut self, txs: Vec<Transaction>) -> Result<(), String> {
        self.slot += 1;
        let b = forge_block(&self.network, &self.forger, &self.tip_block, slot_start(self.slot, 8), txs).unwrap();
        match apply_blocks(&self.storage, &self.network, &[b.clone()], self.tip.clone(), true) {
            Ok(tip) => {
                self.tip = tip;
                self.tip_block = b.clone();
                self.blocks.push(b);
                Ok(())
            }
            Err(e) => {
                self.slot -= 1;
                Err(e.to_string())
            }
        }
    }
    fn rollback(&mut self) {
        let h = self.storage.rollback_last_block().unwrap();
        self.tip_block = self.storage.get_block_by_height(h).unwrap().unwrap();
        self.tip = ChainTip { height: h, id: self.tip_block.id.clone() };
        self.slot -= 1;
        self.blocks.pop();
    }
}


fn tok(keys: &KeyPair, nonce: u64, type_: u16, fee: u64, asset: Value) -> Transaction {
    sign(tx(keys, nonce, json!({ "typeGroup": 3, "type": type_, "fee": fee.to_string(), "asset": { "token": asset } })), keys)
}
fn init(keys: &KeyPair, nonce: u64, id: &str) -> Transaction {
    init_raw(keys, nonce, json!({ "id": id, "decimals": 0, "flags": 3, "initialSupply": "1000", "supplyCap": "100000" }))
}
fn mint_tok(keys: &KeyPair, nonce: u64, id: &str, to: &str, amount: u64) -> Transaction {
    tok(keys, nonce, token::MINT, 100_000_000, json!({ "id": id, "amount": amount.to_string(), "recipientId": to }))
}
fn burn_tok(keys: &KeyPair, nonce: u64, id: &str, amount: u64) -> Transaction {
    tok(keys, nonce, token::BURN, 10_000_000, json!({ "id": id, "amount": amount.to_string() }))
}
fn send_tok(keys: &KeyPair, nonce: u64, id: &str, to: &str, amount: u64) -> Transaction {
    tok(keys, nonce, token::TRANSFER, 10_000_000, json!({ "id": id, "transfers": [{ "recipientId": to, "amount": amount.to_string() }] }))
}
fn meta_tok(keys: &KeyPair, nonce: u64, id: &str, name: &str) -> Transaction {
    tok(keys, nonce, token::META, 100_000_000, json!({ "id": id, "meta": { "name": name } }))
}
fn hand_over(keys: &KeyPair, nonce: u64, id: &str, to: &str) -> Transaction {
    sobj_action(keys, nonce, sobj::ACTION_TRANSFER, sobj::FEE_TRANSFER, id, json!({ "recipientId": to }))
}

struct World {
    c: Chain,
    keys: Vec<KeyPair>,
    addr: Vec<String>,
    id: String,
}
/// alice (0) owns ticker TKN with 1000 units, 100 of them at carol (2); bob is 1.
fn world(fix: bool) -> World {
    let mut c = Chain::new(network(fix));
    let keys: Vec<KeyPair> = ["alice", "bob", "carol"].iter().map(|p| KeyPair::from_passphrase(p).unwrap()).collect();
    let addr: Vec<String> = keys.iter().map(|k| k.address(63).unwrap()).collect();
    c.fund(&keys.iter().collect::<Vec<_>>());
    let reg = ticker(&keys[0], 1, "TKN", "https://tkn.example");
    let id = reg.id.clone().unwrap();
    c.try_block(vec![reg]).unwrap();
    c.try_block(vec![init(&keys[0], 2, &id)]).unwrap();
    c.try_block(vec![send_tok(&keys[0], 3, &id, &addr[2], 100)]).unwrap();
    World { c, keys, addr, id }
}
impl World {
    /// (owner, registry supply, sum of balances, manifest name)
    fn state(&self) -> (Option<String>, Option<u64>, u64, Option<String>) {
        let st = self.c.storage.token_state(&self.id).unwrap();
        let held: u64 = self.addr.iter().map(|a| self.c.storage.get_wallet(a).unwrap().and_then(|w| w.tokens.get(&self.id).copied()).unwrap_or(0)).sum();
        (self.c.storage.token_owner(&self.id).unwrap(), st.as_ref().map(|s| s.supply), held, st.and_then(|s| s.meta).map(|m| m.name))
    }
}

type Scenario = fn(&World) -> Vec<Vec<Transaction>>;
/// (name, blocks, expected (owner index, supply, manifest))
fn scenarios() -> Vec<(&'static str, Scenario, (usize, u64, Option<&'static str>))> {
    vec![
        ("owner mints, then hands the ticker over in the same block", |w| vec![vec![mint_tok(&w.keys[0], 4, &w.id, &w.addr[0], 50), hand_over(&w.keys[0], 5, &w.id, &w.addr[1])]], (1, 1050, None)),
        ("holder burns after the handover in the same block", |w| vec![vec![hand_over(&w.keys[0], 4, &w.id, &w.addr[1]), burn_tok(&w.keys[2], 1, &w.id, 30)]], (1, 970, None)),
        ("holder burns in the block after the handover", |w| vec![vec![hand_over(&w.keys[0], 4, &w.id, &w.addr[1])], vec![burn_tok(&w.keys[2], 1, &w.id, 30)]], (1, 970, None)),
        ("received, minted and handed on in one block", |w| vec![vec![hand_over(&w.keys[0], 4, &w.id, &w.addr[1]), mint_tok(&w.keys[1], 1, &w.id, &w.addr[1], 7), hand_over(&w.keys[1], 2, &w.id, &w.addr[2])]], (2, 1007, None)),
        ("there and back in one block", |w| vec![vec![hand_over(&w.keys[0], 4, &w.id, &w.addr[1]), hand_over(&w.keys[1], 1, &w.id, &w.addr[0])], vec![mint_tok(&w.keys[0], 5, &w.id, &w.addr[0], 5)]], (0, 1005, None)),
        ("there and back over two blocks with a mint on each side", |w| vec![vec![mint_tok(&w.keys[0], 4, &w.id, &w.addr[0], 1), hand_over(&w.keys[0], 5, &w.id, &w.addr[1]), mint_tok(&w.keys[1], 1, &w.id, &w.addr[1], 2)], vec![burn_tok(&w.keys[2], 1, &w.id, 10), hand_over(&w.keys[1], 2, &w.id, &w.addr[0]), mint_tok(&w.keys[0], 6, &w.id, &w.addr[0], 4)]], (0, 997, None)),
        ("manifest published, then handed over in the same block", |w| vec![vec![meta_tok(&w.keys[0], 4, &w.id, "Token"), burn_tok(&w.keys[0], 5, &w.id, 1), hand_over(&w.keys[0], 6, &w.id, &w.addr[1])]], (1, 999, Some("Token"))),
    ]
}

/// With the fix every scenario gives the same registry whether the blocks arrive one by one or in one sync batch,
/// supply equals the sum of balances, and rolling back restores the previous state.
#[test]
fn handover_keeps_supply_and_manifest_with_the_fix() {
    for (name, blocks, (owner, supply, manifest)) in scenarios() {
        let mut live = world(true);
        let before = live.state();
        live.c.storage.set_undo_enabled(true);
        let list = blocks(&live);
        for b in &list {
            live.c.try_block(b.clone()).unwrap_or_else(|e| panic!("{name}: {e}"));
        }
        let want = (Some(live.addr[owner].clone()), Some(supply), supply, manifest.map(str::to_string));
        assert_eq!(live.state(), want, "{name} (block by block)");
        // a syncing node gets the same blocks in one batch
        let synced = world(true);
        let tip = ChainTip { height: synced.c.tip.height, id: synced.c.tip.id.clone() };
        let tail = &live.c.blocks[live.c.blocks.len() - list.len()..];
        apply_blocks(&synced.c.storage, &synced.c.network, tail, tip, true).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(synced.state(), want, "{name} (one batch)");
        for _ in &list {
            live.c.rollback();
        }
        assert_eq!(live.state(), before, "{name} (rolled back)");
        for b in &list {
            live.c.try_block(b.clone()).unwrap();
        }
        assert_eq!(live.state(), want, "{name} (replayed)");
    }
}

/// Before the milestone the old arithmetic is kept bit for bit, so the existing chain replays to the same state.
#[test]
fn legacy_behaviour_is_unchanged_before_the_milestone() {
    let n = Network::mainnet();
    assert!(!n.milestone(12_919_999).token_handover_fix && n.milestone(12_920_000).token_handover_fix);
    let all = scenarios();
    // the mint of the old owner is lost from the registry: supply 1000, balances 1050
    let mut w = world(false);
    for b in (all[0].1)(&w) {
        w.c.try_block(b).unwrap();
    }
    assert_eq!(w.state(), (Some(w.addr[1].clone()), Some(1000), 1050, None));
    // the burn after the handover is lost as well
    let mut w = world(false);
    for b in (all[1].1)(&w) {
        w.c.try_block(b).unwrap();
    }
    assert_eq!(w.state(), (Some(w.addr[1].clone()), Some(1000), 970, None));
    // a block that receives, mints and hands on cannot be written at all
    let mut w = world(false);
    let e = w.c.try_block((all[3].1)(&w).remove(0)).unwrap_err();
    assert!(e.contains("not issued by"), "{e}");
}

fn pay(keys: &KeyPair, nonce: u64, to: &str, fee: u64) -> Transaction {
    sign(tx(keys, nonce, json!({ "type": 0, "fee": fee.to_string(), "amount": "100000000", "recipientId": to })), keys)
}

/// A transaction the pool accepted but that is invalid at its place in the block no longer costs the slot:
/// it is dropped, the block is rebuilt in the same slot with everything else, and the pool forgets it.
#[tokio::test]
async fn forger_drops_the_offender_and_still_forges() {
    for fix in [false, true] {
        let mut w = world(fix);
        let pool = Mempool::new(w.c.storage.clone(), vec![], 100);
        // alice hands the ticker over and (next nonce) still mints: each is fine against the chain state
        let good = vec![hand_over(&w.keys[0], 4, &w.id, &w.addr[1]), pay(&w.keys[1], 1, &w.addr[2], 20_000_000), send_tok(&w.keys[2], 1, &w.id, &w.addr[1], 5)];
        let bad = mint_tok(&w.keys[0], 5, &w.id, &w.addr[0], 50);
        let after_bad = pay(&w.keys[0], 6, &w.addr[1], 20_000_000);
        let mut all = good.clone();
        all.extend([bad.clone(), after_bad.clone()]);
        let (r, e) = pool.add_many(all).await;
        assert_eq!(r.accept.len(), 5, "the pool cannot see the conflict: {e:?}");
        // what the forger used to do: one block from the selection → refused → slot lost, pool unchanged
        let naive = sth_core::delegate::block_builder::select_transactions(&w.c.storage, &w.c.network, pool.all().await, w.c.tip.height + 1).unwrap();
        let e = w.c.try_block(naive).unwrap_err();
        assert!(e.contains("TokenNotOwnerError") && e.contains(bad.id.as_ref().unwrap().as_str()), "{e}");

        let ts = slot_start(w.c.slot + 1, 8);
        let (block, refused) = forge_and_apply(&w.c.storage, &w.c.network, &w.c.forger, None, &w.c.tip_block, ts, pool.all().await).unwrap();
        assert_eq!(refused.len(), 1);
        assert_eq!((refused[0].0.as_str(), refused[0].1.contains("TokenNotOwnerError")), (bad.id.as_ref().unwrap().as_str(), true));
        let ids: Vec<&String> = block.transactions.iter().filter_map(|t| t.id.as_ref()).collect();
        assert_eq!(ids.len(), 3, "everything valid is forged; the sender's later nonce waits");
        assert!(good.iter().all(|t| ids.contains(&t.id.as_ref().unwrap())));
        assert_eq!(w.c.storage.get_last_height().unwrap(), block.height);
        assert_eq!(w.state(), (Some(w.addr[1].clone()), Some(1000), 1000, None));
        pool.evict(&refused).await;
        pool.prune_confirmed().await;
        let left: Vec<String> = pool.all().await.into_iter().filter_map(|t| t.id).collect();
        assert_eq!(left, vec![after_bad.id.clone().unwrap()], "only the transaction behind the dropped nonce is left (it ages out)");
    }
}

/// A selection that cannot be written although no transaction is named (the pre-milestone registry defect): the forger
/// falls back to an empty block instead of stalling the chain, and drops the selection.
#[tokio::test]
async fn forger_falls_back_to_an_empty_block() {
    let w = world(false);
    let poison = vec![hand_over(&w.keys[0], 4, &w.id, &w.addr[1]), mint_tok(&w.keys[1], 1, &w.id, &w.addr[1], 7), hand_over(&w.keys[1], 2, &w.id, &w.addr[2])];
    let ts = slot_start(w.c.slot + 1, 8);
    let (block, refused) = forge_and_apply(&w.c.storage, &w.c.network, &w.c.forger, None, &w.c.tip_block, ts, poison.clone()).unwrap();
    assert_eq!((block.transactions.len(), refused.len()), (0, 3));
    assert_eq!(w.c.storage.get_last_height().unwrap(), block.height);
    assert_eq!(w.state(), (Some(w.addr[0].clone()), Some(1000), 1000, None), "nothing of the refused set was applied");
    // with the fix the same three transactions are simply forged
    let w = world(true);
    let (block, refused) = forge_and_apply(&w.c.storage, &w.c.network, &w.c.forger, None, &w.c.tip_block, slot_start(w.c.slot + 1, 8), poison).unwrap();
    assert_eq!((block.transactions.len(), refused.len()), (3, 0));
    assert_eq!(w.state(), (Some(w.addr[2].clone()), Some(1007), 1007, None));
    // a failure that is not about transactions (slot far in the future) drops nothing
    let w = world(true);
    let e = forge_and_apply(&w.c.storage, &w.c.network, &w.c.forger, None, &w.c.tip_block, slot_start(w.c.slot + 100_000_000, 8), vec![pay(&w.keys[1], 1, &w.addr[2], 20_000_000)]);
    assert!(e.is_err());
    assert_eq!(w.c.storage.get_last_height().unwrap(), w.c.tip.height);
}
