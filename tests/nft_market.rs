//! Author: TechnoL0g
//! SHIP-26 NFT market (typeGroup 4, types 4–6): listing, purchase with royalty to the current ticker owner, cancel;
//! error codes, exact balances, rollback / replay / bulk sync equality, mempool, REST and CLI.

use sth_core::api::{serve_listener, AppState};
use sth_core::config::{Network, MAINNET_EXCEPTIONS_JSON, MAINNET_GENESIS_GZ, MAINNET_MILESTONES_JSON, MAINNET_NETWORK_JSON};
use sth_core::crypto::{deserialize_transaction, serialize_transaction, sha256, sign_schnorr_legacy, transaction_id, transaction_signing_hash, KeyPair, SerializeOptions};
use sth_core::delegate::block_builder::{forge_block, select_transactions};
use sth_core::delegate::round::slot_start;
use sth_core::genesis::mainnet_block;
use sth_core::mempool::Mempool;
use sth_core::models::{nft, sobj, token, Block, Transaction};
use sth_core::storage::Storage;
use sth_core::sync::{apply_blocks, ChainTip};
use serde_json::{json, Value};
use std::sync::Arc;

const STH: u64 = 100_000_000;
const SELL_FEE: u64 = 100_000_000;
const INIT_FEE: u64 = 500_000_000_000;
const MINT_FEE: u64 = 1_000_000_000;
const SMALL_FEE: u64 = 10_000_000;
const FUNDS: i64 = 1_000_000_000_000_000;

/// mainnet rules with sObjects + tokens + NFT active from genesis; `extra` patches the `nft` object (limits for tests)
fn network_nft(extra: &str) -> Network {
    let patch = format!("\"ship11\": true, \"aip36\": true, \"tokens\": true, \"nft\": {{ \"enabled\": true{extra} }}");
    // sObject rules v2 (URL pointers, strict tickers) start at height 3, so height 2 can still register a legacy name
    let ms = MAINNET_MILESTONES_JSON.replace("\"ship11\": true", &patch).replacen("    {\n        \"height\": 151200", "    { \"height\": 3, \"sobjV2\": true },\n    {\n        \"height\": 151200", 1);
    assert!(ms.contains("\"height\": 3,"));
    Network::from_json(MAINNET_NETWORK_JSON, &ms, MAINNET_EXCEPTIONS_JSON, MAINNET_GENESIS_GZ).unwrap()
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
fn nft_init(keys: &KeyPair, nonce: u64, id: &str, cap: u64, royalty: u16) -> Transaction {
    init_raw(keys, nonce, json!({ "id": id, "decimals": 0, "flags": token::FLAG_NFT, "initialSupply": "0", "supplyCap": cap.to_string(), "royaltyBps": royalty }))
}
fn nft_tx(keys: &KeyPair, nonce: u64, type_: u16, fee: u64, asset: Value) -> Transaction {
    tx(keys, nonce, json!({ "typeGroup": 4, "type": type_, "fee": fee.to_string(), "asset": { "nft": asset } }))
}
fn mint(keys: &KeyPair, nonce: u64, id: &str, to: &str, count: u16) -> Transaction {
    sign(nft_tx(keys, nonce, nft::MINT, MINT_FEE * count as u64, json!({ "id": id, "count": count, "recipientId": to })), keys)
}
fn xfer(keys: &KeyPair, nonce: u64, id: &str, serial: u32, to: &str) -> Transaction {
    sign(nft_tx(keys, nonce, nft::TRANSFER, SMALL_FEE, json!({ "id": id, "serial": serial, "recipientId": to })), keys)
}
fn burn(keys: &KeyPair, nonce: u64, id: &str, serial: u32) -> Transaction {
    sign(nft_tx(keys, nonce, nft::BURN, SMALL_FEE, json!({ "id": id, "serial": serial })), keys)
}
fn wire(t: &Transaction) -> Vec<u8> {
    serialize_transaction(t, SerializeOptions::default(), Network::mainnet_ref()).unwrap()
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
    fn holder(&self, id: &str, serial: u32) -> Option<String> {
        self.storage.nft_item(id, serial).unwrap().map(|i| i.holder)
    }
    fn held(&self, addr: &str) -> u32 {
        self.storage.nft_wallet_count(addr).unwrap()
    }
    /// Everything consensus keeps about NFT, for node-to-node comparison.
    fn snapshot(&self, ids: &[&str], wallets: &[&str]) -> Value {
        assert_eq!(self.storage.nft_audit().unwrap(), Vec::<String>::new(), "NFT invariants");
        json!({
            "collections": ids.iter().map(|id| serde_json::to_value(self.storage.nft_collection(id).unwrap()).unwrap()).collect::<Vec<_>>(),
            "items": ids.iter().map(|id| serde_json::to_value(self.storage.nft_items(id, 0, usize::MAX).unwrap()).unwrap()).collect::<Vec<_>>(),
            "wallets": wallets.iter().map(|w| json!([self.held(w), self.storage.nft_wallet_items(w, 0, usize::MAX).unwrap()])).collect::<Vec<_>>(),
        })
    }
}

fn expect(r: Result<(), String>, code: &str) {
    let e = r.expect_err(code);
    assert!(e.contains(code), "expected {code}, got: {e}");
}


fn market() -> Network {
    network_nft(", \"market\": true")
}
fn sell(keys: &KeyPair, nonce: u64, id: &str, serial: u32, price: u64) -> Transaction {
    sign(nft_tx(keys, nonce, nft::SELL, SELL_FEE, json!({ "id": id, "serial": serial, "price": price.to_string() })), keys)
}
fn buy(keys: &KeyPair, nonce: u64, id: &str, serial: u32, price: u64) -> Transaction {
    sign(nft_tx(keys, nonce, nft::BUY, SMALL_FEE, json!({ "id": id, "serial": serial, "price": price.to_string() })), keys)
}
fn cancel(keys: &KeyPair, nonce: u64, id: &str, serial: u32) -> Transaction {
    sign(nft_tx(keys, nonce, nft::CANCEL, SMALL_FEE, json!({ "id": id, "serial": serial })), keys)
}
fn hand_over(keys: &KeyPair, nonce: u64, id: &str, to: &str) -> Transaction {
    sobj_action(keys, nonce, sobj::ACTION_TRANSFER, sobj::FEE_TRANSFER, id, json!({ "recipientId": to }))
}

struct World {
    c: Chain,
    k: Vec<KeyPair>,
    a: Vec<String>,
    id: String,
}
impl World {
    /// alice (0) owns collection CAT (cap 20, royalty `bps`) and holds #1..#3; bob (1) holds #4..#6; carol 2, dave 3.
    fn new(net: Network, bps: u16) -> Self {
        let mut c = Chain::new(net);
        let k: Vec<KeyPair> = ["alice", "bob", "carol", "dave"].iter().map(|p| KeyPair::from_passphrase(p).unwrap()).collect();
        let a: Vec<String> = k.iter().map(|x| x.address(63).unwrap()).collect();
        c.fund(&k.iter().collect::<Vec<_>>());
        c.try_block(vec![]).unwrap();
        let reg = ticker(&k[0], 1, "CAT", "https://cats.example/meta");
        let id = reg.id.clone().unwrap();
        c.try_block(vec![reg]).unwrap();
        c.try_block(vec![nft_init(&k[0], 2, &id, 20, bps)]).unwrap();
        c.try_block(vec![mint(&k[0], 3, &id, &a[0], 3), mint(&k[0], 4, &id, &a[1], 3)]).unwrap();
        c.storage.set_undo_enabled(true);
        World { c, k, a, id }
    }
    fn bal(&self, i: usize) -> i64 {
        self.c.storage.get_wallet(&self.a[i]).unwrap().map(|w| w.balance).unwrap_or(0)
    }
    fn bals(&self) -> Vec<i64> {
        (0..4).map(|i| self.bal(i)).collect()
    }
    fn price(&self, serial: u32) -> Option<u64> {
        self.c.storage.nft_item(&self.id, serial).unwrap().and_then(|i| i.price)
    }
    /// NFT state + STH balances + nonces: everything a node must agree on.
    fn state(&self) -> Value {
        let w: Vec<&str> = self.a.iter().map(String::as_str).collect();
        let nonces: Vec<u64> = self.a.iter().map(|a| self.c.storage.get_wallet(a).unwrap().map(|w| w.nonce).unwrap_or(0)).collect();
        json!({ "nft": self.c.snapshot(&[&self.id], &w), "balances": self.bals(), "nonces": nonces, "orders": self.c.storage.nft_orders(&self.id, 0, 100).unwrap().iter().map(|(s, _)| *s).collect::<Vec<_>>() })
    }
}

#[test]
fn wire_sizes_and_activation() {
    let keys = KeyPair::from_passphrase("alice").unwrap();
    let id = "ab".repeat(32);
    let (s, b, c) = (sell(&keys, 1, &id, 7, 12_345), buy(&keys, 1, &id, 7, 12_345), cancel(&keys, 1, &id, 7));
    assert_eq!((wire(&s).len(), wire(&b).len(), wire(&c).len()), (167, 167, 159), "header 59 + id 32 + serial 4 (+ price 8) + signature 64");
    for t in [&s, &b, &c] {
        let back = deserialize_transaction(&wire(t)).unwrap();
        assert_eq!((back.nft_asset(), back.id.clone()), (t.nft_asset(), t.id.clone()));
    }
    assert_eq!(s.nft_asset().unwrap().price, Some(12_345));
    // type 3 stays reserved
    let reserved = nft_tx(&keys, 1, 3, SMALL_FEE, json!({ "id": id, "serial": 7 }));
    assert!(!reserved.is_nft());

    // NFT on, market off: market transactions are refused, everything else works
    let mut w = World::new(network_nft(""), 500);
    expect(w.c.try_block(vec![sell(&w.k[0], 5, &w.id, 1, STH)]), "nft_not_active");
    expect(w.c.try_block(vec![cancel(&w.k[0], 5, &w.id, 1)]), "nft_not_active");
    expect(w.c.try_block(vec![buy(&w.k[1], 1, &w.id, 1, STH)]), "nft_not_active");
    w.c.try_block(vec![xfer(&w.k[0], 5, &w.id, 1, &w.a[1])]).unwrap();
    // mainnet: with NFT at 13 300 000
    let n = Network::mainnet();
    assert!(!n.milestone(12_919_999).nft.market && n.milestone(12_920_000).nft.market);
}

#[test]
fn royalty_goes_to_the_current_ticker_owner() {
    // the example of the plan, 5 %
    let mut w = World::new(market(), 500);
    let before = w.bals();
    w.c.try_block(vec![sell(&w.k[0], 5, &w.id, 1, 1000 * STH)]).unwrap();
    assert_eq!((w.price(1), w.c.holder(&w.id, 1)), (Some(1000 * STH), Some(w.a[0].clone())), "listed, still held by the seller");
    assert_eq!(before[0] - w.bal(0), SELL_FEE as i64, "listing costs 1 STH");
    // the collection owner sells: no royalty
    w.c.try_block(vec![buy(&w.k[1], 1, &w.id, 1, 1000 * STH)]).unwrap();
    assert_eq!((w.price(1), w.c.holder(&w.id, 1)), (None, Some(w.a[1].clone())));
    assert_eq!(w.bal(0) - before[0], (1000 * STH - SELL_FEE) as i64, "owner receives the full 1000");
    assert_eq!(before[1] - w.bal(1), (1000 * STH + SMALL_FEE) as i64, "buyer pays price + 0.1");
    // user1 (bob) sells to user2 (carol) for 2000: owner 100, bob 1900
    let before = w.bals();
    w.c.try_block(vec![sell(&w.k[1], 2, &w.id, 1, 2000 * STH)]).unwrap();
    w.c.try_block(vec![buy(&w.k[2], 1, &w.id, 1, 2000 * STH)]).unwrap();
    assert_eq!(w.bal(0) - before[0], (100 * STH) as i64);
    assert_eq!(w.bal(1) - before[1], (1900 * STH - SELL_FEE) as i64);
    assert_eq!(before[2] - w.bal(2), (2000 * STH + SMALL_FEE) as i64);
    assert_eq!((w.c.held(&w.a[0]), w.c.held(&w.a[1]), w.c.held(&w.a[2])), (2, 3, 1));

    // the ticker is handed to dave: the next royalty is his; when he sells himself there is none
    w.c.try_block(vec![hand_over(&w.k[0], 6, &w.id, &w.a[3])]).unwrap();
    let before = w.bals();
    w.c.try_block(vec![sell(&w.k[2], 2, &w.id, 1, 300 * STH)]).unwrap();
    w.c.try_block(vec![buy(&w.k[3], 1, &w.id, 1, 300 * STH)]).unwrap();
    assert_eq!((w.bal(0) - before[0], w.bal(2) - before[2]), (0, (285 * STH - SELL_FEE) as i64), "alice no longer earns; carol receives the price minus 5 %");
    assert_eq!(before[3] - w.bal(3), (300 * STH + SMALL_FEE - 15 * STH) as i64, "dave, the new owner, bought: the royalty came back to him");
    let before = w.bals();
    w.c.try_block(vec![sell(&w.k[3], 2, &w.id, 1, 50 * STH), buy(&w.k[0], 7, &w.id, 1, 50 * STH)]).unwrap();
    assert_eq!((w.bal(3) - before[3], before[0] - w.bal(0)), ((50 * STH - SELL_FEE) as i64, (50 * STH + SMALL_FEE) as i64));

    // sold, ticker handed over and bought in ONE block: the royalty follows the owner at the purchase
    let before = w.bals();
    w.c.try_block(vec![sell(&w.k[1], 3, &w.id, 4, 1000 * STH), hand_over(&w.k[3], 3, &w.id, &w.a[2]), buy(&w.k[0], 8, &w.id, 4, 1000 * STH)]).unwrap();
    assert_eq!(w.bal(2) - before[2], (50 * STH) as i64, "carol owns the ticker when the purchase happens");
    assert_eq!(w.bal(1) - before[1], (950 * STH - SELL_FEE) as i64);

    // integer arithmetic, rounded down
    let mut w = World::new(market(), 250);
    let before = w.bals();
    w.c.try_block(vec![sell(&w.k[1], 1, &w.id, 4, 199), sell(&w.k[1], 2, &w.id, 5, 1), sell(&w.k[1], 3, &w.id, 6, 39)]).unwrap();
    w.c.try_block(vec![buy(&w.k[2], 1, &w.id, 4, 199), buy(&w.k[2], 2, &w.id, 5, 1), buy(&w.k[2], 3, &w.id, 6, 39)]).unwrap();
    assert_eq!(w.bal(0) - before[0], 4, "199 × 2.5 % = 4.975 → 4; 1 → 0; 39 → 0.975 → 0");
    assert_eq!(w.bal(1) - before[1], 239 - 4 - 3 * SELL_FEE as i64);
    assert_eq!(before[2] - w.bal(2), 239 + 3 * SMALL_FEE as i64);
    // nothing is created or lost: the three wallets changed by exactly the fees
    let fees = (3 * SELL_FEE + 3 * SMALL_FEE) as i64;
    assert_eq!(before.iter().sum::<i64>() - w.bals().iter().sum::<i64>(), fees);
    // zero royalty collection
    let mut w = World::new(market(), 0);
    let before = w.bals();
    w.c.try_block(vec![sell(&w.k[1], 1, &w.id, 4, 77 * STH), buy(&w.k[2], 1, &w.id, 4, 77 * STH)]).unwrap();
    assert_eq!((w.bal(0) - before[0], w.bal(1) - before[1]), (0, (77 * STH - SELL_FEE) as i64));
}

#[test]
fn error_codes_and_locking() {
    let mut w = World::new(network_nft(", \"market\": true, \"maxPerWallet\": 4"), 500);
    let id = w.id.clone();
    let poor = KeyPair::from_passphrase("poor").unwrap();
    w.c.storage.update_wallet_state(&poor.address(63).unwrap(), (5 * STH) as i64, 0).unwrap();

    expect(w.c.try_block(vec![sell(&w.k[1], 1, &id, 1, STH)]), "not_nft_holder");
    expect(w.c.try_block(vec![sell(&w.k[0], 5, &id, 9, STH)]), "nft_not_found");
    expect(w.c.try_block(vec![sell(&w.k[0], 5, &id, 1, 0)]), "nft_price_invalid");
    expect(w.c.try_block(vec![sell(&w.k[0], 5, &id, 1, nft::MAX_PRICE + 1)]), "nft_price_invalid");
    expect(w.c.try_block(vec![sign(nft_tx(&w.k[0], 5, nft::SELL, SMALL_FEE, json!({ "id": id, "serial": 1, "price": "5" })), &w.k[0])]), "StaticFeeMismatchError");
    expect(w.c.try_block(vec![sign(nft_tx(&w.k[0], 5, nft::SELL, SELL_FEE, json!({ "id": id, "serial": 1 })), &w.k[0])]), "nft_price_invalid");
    expect(w.c.try_block(vec![sign(nft_tx(&w.k[0], 5, nft::CANCEL, SMALL_FEE, json!({ "id": id, "serial": 1, "price": "5" })), &w.k[0])]), "nft_id_invalid");
    expect(w.c.try_block(vec![sign(nft_tx(&w.k[0], 5, nft::SELL, SELL_FEE, json!({ "id": id, "serial": 1, "price": "5", "recipientId": w.a[1] })), &w.k[0])]), "nft_id_invalid");
    expect(w.c.try_block(vec![buy(&w.k[1], 1, &id, 1, STH)]), "nft_not_listed");
    expect(w.c.try_block(vec![cancel(&w.k[0], 5, &id, 1)]), "nft_not_listed");

    w.c.try_block(vec![sell(&w.k[0], 5, &id, 1, 10 * STH)]).unwrap();
    // a listed item is locked
    expect(w.c.try_block(vec![sell(&w.k[0], 6, &id, 1, 20 * STH)]), "nft_listed");
    expect(w.c.try_block(vec![xfer(&w.k[0], 6, &id, 1, &w.a[2])]), "nft_listed");
    expect(w.c.try_block(vec![burn(&w.k[0], 6, &id, 1)]), "nft_listed");
    expect(w.c.try_block(vec![sobj_action(&w.k[0], 6, sobj::ACTION_RESIGN, sobj::FEE_RESIGN, &id, json!({}))]), "collection_not_empty");
    expect(w.c.try_block(vec![cancel(&w.k[1], 1, &id, 1)]), "not_nft_holder");
    // buying
    expect(w.c.try_block(vec![buy(&w.k[2], 1, &id, 1, 9 * STH)]), "nft_price_mismatch");
    expect(w.c.try_block(vec![buy(&w.k[2], 1, &id, 1, 11 * STH)]), "nft_price_mismatch");
    expect(w.c.try_block(vec![buy(&w.k[0], 6, &id, 1, 10 * STH)]), "nft_self_buy");
    expect(w.c.try_block(vec![buy(&poor, 1, &id, 1, 10 * STH)]), "nft_insufficient_balance");
    expect(w.c.try_block(vec![buy(&w.k[2], 1, &id, 1, 10 * STH), buy(&w.k[3], 1, &id, 1, 10 * STH)]), "nft_not_listed");
    // the seller re-prices by cancel + sell; the old price no longer buys
    w.c.try_block(vec![cancel(&w.k[0], 6, &id, 1), sell(&w.k[0], 7, &id, 1, 30 * STH)]).unwrap();
    expect(w.c.try_block(vec![buy(&w.k[2], 1, &id, 1, 10 * STH)]), "nft_price_mismatch");
    // wallet limit (4): bob holds 3, buys one, cannot buy another
    w.c.try_block(vec![sell(&w.k[0], 8, &id, 2, STH)]).unwrap();
    w.c.try_block(vec![buy(&w.k[1], 1, &id, 1, 30 * STH)]).unwrap();
    expect(w.c.try_block(vec![buy(&w.k[1], 2, &id, 2, STH)]), "wallet_nft_limit");
    // exactly enough: price + fee
    let exact = KeyPair::from_passphrase("exact").unwrap();
    w.c.storage.update_wallet_state(&exact.address(63).unwrap(), (STH + SMALL_FEE) as i64, 0).unwrap();
    w.c.try_block(vec![buy(&exact, 1, &id, 2, STH)]).unwrap();
    assert_eq!(w.c.storage.get_wallet(&exact.address(63).unwrap()).unwrap().unwrap().balance, 0);
    // after a sale the item is free again
    w.c.storage.update_wallet_state(&exact.address(63).unwrap(), STH as i64, 0).unwrap();
    w.c.try_block(vec![xfer(&exact, 2, &id, 2, &w.a[2])]).unwrap();
    assert_eq!(w.c.holder(&id, 2), Some(w.a[2].clone()));
    assert_eq!(w.c.storage.nft_audit().unwrap(), Vec::<String>::new());
    assert_eq!(w.c.storage.nft_collection(&id).unwrap().unwrap().listed, 0);
}
#[test]
fn rollback_replay_and_bulk_sync_agree() {
    let mut w = World::new(market(), 500);
    let id = w.id.clone();
    let (k, a) = (w.k.iter().map(|x| KeyPair::from_private_key(x.private_key()).unwrap()).collect::<Vec<_>>(), w.a.clone());
    let blocks: Vec<Vec<Transaction>> = vec![
        // listings, one withdrawn in the same block
        vec![sell(&k[0], 5, &id, 1, 100 * STH), sell(&k[0], 6, &id, 2, 200 * STH), sell(&k[1], 1, &id, 4, 40 * STH), cancel(&k[0], 7, &id, 2)],
        // bought, re-listed and bought again in one block; bought and burned in one block
        vec![buy(&k[2], 1, &id, 1, 100 * STH), sell(&k[2], 2, &id, 1, 150 * STH), buy(&k[3], 1, &id, 1, 150 * STH), buy(&k[3], 2, &id, 4, 40 * STH), burn(&k[3], 3, &id, 4)],
        // mint, list and sell in one block; a transfer of the freshly bought item
        vec![mint(&k[0], 8, &id, &a[1], 2), sell(&k[1], 2, &id, 7, 5 * STH), buy(&k[2], 3, &id, 7, 5 * STH), xfer(&k[2], 4, &id, 7, &a[0]), sell(&k[1], 3, &id, 8, 9 * STH)],
        // ticker handover between listing and purchase; cancel + re-list + buy
        vec![hand_over(&k[0], 9, &id, &a[3]), buy(&k[0], 10, &id, 8, 9 * STH), sell(&k[3], 4, &id, 1, 11 * STH), cancel(&k[3], 5, &id, 1), sell(&k[3], 6, &id, 1, 12 * STH), buy(&k[1], 4, &id, 1, 12 * STH)],
        vec![sell(&k[1], 5, &id, 5, 3 * STH), sell(&k[1], 6, &id, 6, 4 * STH), sell(&k[0], 11, &id, 3, 6 * STH)],
    ];
    let mut states = vec![w.state()];
    for b in &blocks {
        w.c.try_block(b.clone()).unwrap();
        states.push(w.state());
    }
    assert_eq!(states.last().unwrap()["orders"], json!([3, 5, 6]));
    // roll everything back, checking every intermediate state, then replay
    for i in (0..blocks.len()).rev() {
        w.c.rollback();
        assert_eq!(w.state(), states[i], "after rolling back block {i}");
    }
    for (i, b) in blocks.iter().enumerate() {
        w.c.try_block(b.clone()).unwrap();
        assert_eq!(w.state(), states[i + 1], "after replaying block {i}");
    }
    // a syncing node: the same blocks in one batch, and in two batches
    for split in [0, 2] {
        let other = World::new(market(), 500);
        let tail = &w.c.blocks[w.c.blocks.len() - blocks.len()..];
        let mut tip = ChainTip { height: other.c.tip.height, id: other.c.tip.id.clone() };
        if split > 0 {
            tip = apply_blocks(&other.c.storage, &other.c.network, &tail[..split], tip, true).unwrap();
        }
        apply_blocks(&other.c.storage, &other.c.network, &tail[split..], tip, true).unwrap();
        assert_eq!(other.state(), *states.last().unwrap(), "bulk sync, split at {split}");
    }
}

#[tokio::test]
async fn mempool_rest_and_cli() {
    use clap::Parser;
    let net = market();
    let mut w = World::new(net.clone(), 500);
    let id = w.id.clone();
    let mempool = Arc::new(Mempool::new(w.c.storage.clone(), vec![], 100));
    let app = Arc::new(AppState::new(w.c.storage.clone(), mempool.clone(), vec![]));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { serve_listener(app, listener).await.unwrap() });
    let get = |path: String| {
        let base = base.clone();
        async move {
            let r = reqwest::get(format!("{base}{path}")).await.unwrap();
            (r.status().as_u16(), r.json::<Value>().await.unwrap())
        }
    };
    let run = |who: &'static str, args: Vec<&str>| {
        let base = base.clone();
        let mut argv = vec!["tx".to_string(), "--passphrase".into(), who.into()];
        argv.extend(args.iter().map(|x| x.to_string()));
        async move {
            let cli = Cli::try_parse_from(argv).map_err(|e| e.to_string())?;
            sth_core::cli::run(sth_core::cli::ChainSource::Api(base), cli.tx).await.map_err(|e| format!("{e:#}"))
        }
    };
    async fn forge(c: &mut Chain, net: &Network, pool: &Mempool) -> usize {
        let txs = select_transactions(&c.storage, net, pool.all().await, c.tip.height + 1).unwrap();
        let n = txs.len();
        c.try_block(txs).unwrap();
        pool.prune_confirmed().await;
        n
    }
    let code = |e: &std::collections::HashMap<String, sth_core::mempool::PoolError>, t: &Transaction| e.get(t.id.as_ref().unwrap()).map(|x| format!("{} {}", x.type_, x.message)).unwrap_or_default();

    // ---- CLI: list
    let e = run("bob", vec!["nft-sell", "--nft", "CAT-1", "--price", "10"]).await.unwrap_err();
    assert!(e.contains("not_nft_holder"), "{e}");
    let e = run("alice", vec!["nft-sell", "--nft", "CAT-1", "--price", "0"]).await.unwrap_err();
    assert!(e.contains("nft_price_invalid"), "{e}");
    let e = run("bob", vec!["nft-buy", "--nft", "CAT-1"]).await.unwrap_err();
    assert!(e.contains("nft_not_listed"), "{e}");
    run("alice", vec!["nft-sell", "--nft", "cat-1", "--price", "1000"]).await.unwrap();
    run("bob", vec!["nft-sell", "--nft", "CAT-4", "--price", "2000.5"]).await.unwrap();
    run("bob", vec!["nft-sell", "--nft", "CAT-5", "--price", "7", "--nonce", "2"]).await.unwrap();
    assert_eq!(forge(&mut w.c, &net, &mempool).await, 3);

    // ---- REST
    let (_, v) = get("/api/nft/CAT-4".into()).await;
    assert_eq!((v["data"]["listed"].as_bool(), v["data"]["price"].as_str()), (Some(true), Some("200050000000")));
    assert_eq!(get("/api/nft/CAT-2".into()).await.1["data"]["price"], Value::Null);
    assert_eq!(get("/api/nft/CAT".into()).await.1["data"]["listed"], 3);
    let (s, v) = get("/api/nft/CAT/orders".into()).await;
    assert_eq!((s, v["meta"]["totalCount"].as_u64()), (200, Some(3)));
    let o = v["data"].as_array().unwrap();
    assert_eq!(o.iter().map(|x| x["nft"].as_str().unwrap()).collect::<Vec<_>>(), vec!["CAT-1", "CAT-4", "CAT-5"]);
    // the owner's own listing pays no royalty; bob's pays 5 % to alice
    assert_eq!((o[0]["royalty"].as_str(), o[0]["sellerReceives"].as_str()), (Some("0"), Some("100000000000")));
    assert_eq!((o[1]["seller"].as_str(), o[1]["royalty"].as_str(), o[1]["sellerReceives"].as_str(), o[1]["royaltyRecipient"].as_str()), (Some(w.a[1].as_str()), Some("10002500000"), Some("190047500000"), Some(w.a[0].as_str())));
    let (_, v) = get("/api/nft/CAT/orders?limit=2&page=2".into()).await;
    assert_eq!(v["data"].as_array().unwrap().len(), 1);
    let (_, v) = get(format!("/api/wallets/{}/nft-orders", w.a[1])).await;
    assert_eq!((v["meta"]["totalCount"].as_u64(), v["data"].as_array().unwrap().len()), (Some(2), 2));
    assert_eq!(get(format!("/api/wallets/{}/nft-orders", w.a[2])).await.1["meta"]["totalCount"], 0);
    assert_eq!(get("/api/nft/NOPE/orders".into()).await.0, 404);
    let (_, v) = get("/api/node/configuration".into()).await;
    let n = &v["data"]["constants"]["nft"];
    assert_eq!((n["market"].as_bool(), n["fees"]["sell"].as_str(), n["fees"]["buy"].as_str(), n["fees"]["cancel"].as_str()), (Some(true), Some("100000000"), Some("10000000"), Some("10000000")));
    assert_eq!(get("/api/transactions/types".into()).await.1["data"]["4"]["NftBuy"], 5);

    // ---- mempool
    let poor = KeyPair::from_passphrase("poor").unwrap();
    w.c.storage.update_wallet_state(&poor.address(63).unwrap(), (5 * STH) as i64, 0).unwrap();
    let t = buy(&poor, 1, &id, 5, 7 * STH);
    let (r, e) = mempool.add_many(vec![t.clone()]).await;
    assert!(r.accept.is_empty(), "a buyer without the funds is refused: {e:?}");
    let t = buy(&w.k[2], 1, &id, 5, 6 * STH);
    let (_, e) = mempool.add_many(vec![t.clone()]).await;
    assert!(code(&e, &t).starts_with("nft_price_mismatch"), "{e:?}");
    let t = xfer(&w.k[1], 3, &id, 5, &w.a[2]);
    let (_, e) = mempool.add_many(vec![t.clone()]).await;
    assert!(code(&e, &t).starts_with("nft_listed"), "{e:?}");

    // ---- CLI: buy / cancel
    let e = run("carol", vec!["nft-buy", "--nft", "CAT-4", "--max-price", "2000"]).await.unwrap_err();
    assert!(e.contains("nft_price_mismatch"), "{e}");
    let before = w.bals();
    run("carol", vec!["nft-buy", "--nft", "CAT-4", "--max-price", "2000.5"]).await.unwrap();
    // a second buyer of the same item waits for nothing: refused while the first is pending
    let t = buy(&w.k[3], 1, &id, 4, 200_050_000_000);
    let (_, e) = mempool.add_many(vec![t.clone()]).await;
    assert!(code(&e, &t).starts_with("ERR_PENDING"), "{e:?}");
    run("bob", vec!["nft-cancel", "--nft", "CAT-5"]).await.unwrap();
    let e = run("carol", vec!["nft-cancel", "--nft", "CAT-1"]).await.unwrap_err();
    assert!(e.contains("not_nft_holder"), "{e}");
    assert_eq!(forge(&mut w.c, &net, &mempool).await, 2);
    assert_eq!((w.c.holder(&id, 4), w.price(4), w.price(5), w.price(1)), (Some(w.a[2].clone()), None, None, Some(1000 * STH)));
    assert_eq!(w.bal(0) - before[0], 10_002_500_000, "royalty 5 % of 2000.5");
    assert_eq!(w.bal(1) - before[1], 190_047_500_000 - SMALL_FEE as i64);
    assert_eq!(before[2] - w.bal(2), 200_050_000_000 + SMALL_FEE as i64);
    assert_eq!(get("/api/nft/CAT/orders".into()).await.1["meta"]["totalCount"], 1);
    assert_eq!(w.c.storage.nft_audit().unwrap(), Vec::<String>::new());
}

#[tokio::test]
async fn history_mint_serials_and_sale_income() {
    let mut w = World::new(market(), 500);
    let id = w.id.clone();
    let (alice, bob, carol, dave) = (w.a[0].clone(), w.a[1].clone(), w.a[2].clone(), w.a[3].clone());
    // bob lists #4, carol buys it (royalty 5 % to alice), hands it to dave, dave burns it; alice mints #7..#10
    let b = buy(&w.k[2], 1, &id, 4, 2000 * STH);
    let m = mint(&w.k[0], 5, &id, &dave, 4);
    w.c.try_block(vec![sell(&w.k[1], 1, &id, 4, 2000 * STH)]).unwrap();
    w.c.try_block(vec![b.clone()]).unwrap();
    w.c.try_block(vec![m.clone(), xfer(&w.k[2], 2, &id, 4, &dave)]).unwrap();
    w.c.try_block(vec![burn(&w.k[3], 1, &id, 4)]).unwrap();
    let (b_id, m_id) = (b.id.clone().unwrap(), m.id.clone().unwrap());

    let (total, h) = w.c.storage.nft_history(&id, 4, 0, 100, true).unwrap();
    assert_eq!((total, h.iter().map(|e| e.event.as_str()).collect::<Vec<_>>()), (5, vec!["mint", "sell", "buy", "transfer", "burn"]));
    assert_eq!((h[0].from.as_deref(), h[0].to.as_deref()), (Some(alice.as_str()), Some(bob.as_str())));
    assert_eq!((h[2].from.as_deref(), h[2].to.as_deref(), h[2].price, h[2].royalty, h[2].royalty_recipient.as_deref()), (Some(bob.as_str()), Some(carol.as_str()), Some(2000 * STH), Some(100 * STH), Some(alice.as_str())));
    assert_eq!(w.c.storage.nft_mint_first_serial(&m_id).unwrap(), Some(7));
    assert_eq!(w.c.storage.nft_history(&id, 9, 0, 100, true).unwrap().1[0].tx_id, m_id);

    let app = Arc::new(AppState::new(w.c.storage.clone(), Arc::new(Mempool::new(w.c.storage.clone(), vec![], 100)), vec![]));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { serve_listener(app, listener).await.unwrap() });
    let get = |path: String| {
        let base = base.clone();
        async move {
            let r = reqwest::get(format!("{base}{path}")).await.unwrap();
            (r.status().as_u16(), r.json::<Value>().await.unwrap())
        }
    };
    let ids = |v: &Value| v["data"].as_array().unwrap().iter().map(|t| t["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();

    // ---- history of an item, burned or not
    let (code, v) = get("/api/nft/CAT-4/history".into()).await;
    assert_eq!((code, v["meta"]["totalCount"].as_u64(), v["data"][0]["event"].as_str(), v["data"][0]["nft"].as_str()), (200, Some(5), Some("burn"), Some("CAT-4")));
    let (_, v) = get("/api/nft/CAT/4/history?orderBy=height:asc".into()).await;
    let e = &v["data"][2];
    assert_eq!((v["data"][0]["event"].as_str(), e["event"].as_str(), e["txId"].as_str()), (Some("mint"), Some("buy"), Some(b_id.as_str())));
    assert_eq!((e["from"].as_str(), e["to"].as_str(), e["price"].as_str(), e["royalty"].as_str(), e["royaltyRecipient"].as_str(), e["sellerReceives"].as_str()), (Some(bob.as_str()), Some(carol.as_str()), Some("200000000000"), Some("10000000000"), Some(alice.as_str()), Some("190000000000")));
    assert!(e["timestamp"]["unix"].is_number() && e["height"].is_number());
    assert_eq!(get("/api/nft/CAT/4/history?limit=2&page=3".into()).await.1["data"].as_array().unwrap().len(), 1);
    assert_eq!(get("/api/nft/CAT-4".into()).await.0, 404, "the item itself is burned");
    assert_eq!(get("/api/nft/CAT-11/history".into()).await.0, 404, "never minted");
    assert_eq!(get("/api/nft/CAT-04/history".into()).await.0, 400);
    assert_eq!(get("/api/nft/NOPE-1/history".into()).await.0, 404);

    // ---- serial range on the mint, payout on the purchase
    let (_, v) = get(format!("/api/transactions/{m_id}")).await;
    let r = &v["data"]["nftResult"];
    assert_eq!((r["firstSerial"].as_u64(), r["lastSerial"].as_u64(), r["collection"].as_str(), r["items"].clone()), (Some(7), Some(10), Some("CAT"), json!(["CAT-7", "CAT-8", "CAT-9", "CAT-10"])));
    let (_, v) = get(format!("/api/transactions/{b_id}")).await;
    let r = &v["data"]["nftResult"];
    assert_eq!((r["nft"].as_str(), r["seller"].as_str(), r["buyer"].as_str(), r["royalty"].as_str(), r["royaltyRecipient"].as_str(), r["sellerReceives"].as_str()), (Some("CAT-4"), Some(bob.as_str()), Some(carol.as_str()), Some("10000000000"), Some(alice.as_str()), Some("190000000000")));

    // ---- the purchase is in the history of the seller and of the royalty recipient
    for who in [&bob, &alice] {
        assert!(ids(&get(format!("/api/wallets/{who}/transactions/received")).await.1).contains(&b_id), "received of {who}");
        assert!(ids(&get(format!("/api/wallets/{who}/transactions")).await.1).contains(&b_id), "all of {who}");
        assert!(ids(&get(format!("/api/transactions?recipientId={who}")).await.1).contains(&b_id), "recipientId {who}");
        assert!(!ids(&get(format!("/api/wallets/{who}/transactions/sent")).await.1).contains(&b_id));
    }
    assert!(!ids(&get(format!("/api/wallets/{carol}/transactions/received")).await.1).contains(&b_id), "the buyer sent it");
    assert!(ids(&get(format!("/api/wallets/{carol}/transactions/sent")).await.1).contains(&b_id));
    assert!(!ids(&get(format!("/api/wallets/{dave}/transactions")).await.1).contains(&b_id));

    // ---- rollback removes the records again
    for _ in 0..3 {
        w.c.rollback();
    }
    assert_eq!(w.c.storage.nft_history(&id, 4, 0, 100, true).unwrap().1.iter().map(|e| e.event.clone()).collect::<Vec<_>>(), vec!["mint", "sell"]);
    assert_eq!((w.c.storage.nft_mint_first_serial(&m_id).unwrap(), w.c.storage.nft_history(&id, 9, 0, 100, true).unwrap().0), (None, 0));
    for who in [&bob, &alice] {
        assert!(!w.c.storage.transaction_ids(Some(who)).unwrap().contains(&b_id), "index of {who} after the rollback");
    }
    assert_eq!(get("/api/nft/CAT-4/history".into()).await.1["meta"]["totalCount"], 2);
    // replay: the same records
    w.c.try_block(vec![b.clone()]).unwrap();
    assert!(w.c.storage.transaction_ids(Some(&bob)).unwrap().contains(&b_id));
    assert_eq!(w.c.storage.nft_audit().unwrap(), Vec::<String>::new());
}

/// The seller's and royalty recipient's index records follow the purchase into the flat (cold) transaction index.
#[test]
fn sale_income_survives_the_move_to_the_flat_index() {
    let mut w = World::new(market(), 500);
    let id = w.id.clone();
    let b = buy(&w.k[2], 1, &id, 4, 2000 * STH);
    w.c.try_block(vec![sell(&w.k[1], 1, &id, 4, 2000 * STH)]).unwrap();
    w.c.try_block(vec![b.clone()]).unwrap();
    let buy_height = w.c.tip.height;
    // one newer transaction stays in the hot window, so the purchase is moved
    w.c.try_block(vec![xfer(&w.k[0], 5, &id, 1, &w.a[3])]).unwrap();
    for _ in 0..3 {
        w.c.try_block(vec![]).unwrap();
    }
    let dir = tempfile::tempdir().unwrap();
    let s = Storage::open_with_options(dir.path(), w.c.network.clone(), 16, sth_core::storage::HistoryOptions::default()).unwrap();
    sth_core::genesis::ensure_genesis(&s, &w.c.network).unwrap();
    for a in &w.a {
        s.update_wallet_state(a, FUNDS, 0).unwrap();
    }
    apply_blocks(&s, &w.c.network, &w.c.blocks, ChainTip { height: 1, id: mainnet_block().unwrap().id }, true).unwrap();
    let b_id = b.id.clone().unwrap();
    let listed = |addr: &str| s.transaction_index(Some(addr), 0..=u64::MAX, false).map(|e| e.unwrap()).any(|e| e.id == b_id && e.height == buy_height);
    assert!(listed(&w.a[0]) && listed(&w.a[1]) && listed(&w.a[2]) && !listed(&w.a[3]), "royalty recipient, seller, buyer — in sled");
    s.set_history_window(1, 2);
    assert!(s.archive_history(&std::sync::atomic::AtomicBool::new(false), |_| {}).unwrap() > 0);
    let st = s.history_status().unwrap();
    assert!(st.copied_height >= buy_height, "the purchase left sled: {st:?}, buy at {buy_height}");
    assert!(listed(&w.a[0]) && listed(&w.a[1]) && listed(&w.a[2]) && !listed(&w.a[3]), "… and in the flat index");
}

#[derive(clap::Parser)]
struct Cli {
    #[command(flatten)]
    tx: sth_core::cli::TxArgs,
}
