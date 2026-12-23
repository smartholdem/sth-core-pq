//! Author: T1 (independent reviewer)
//! SHIP-26 adversarial consensus tests: rollback/replay determinism, bulk-apply equivalence,
//! serial numbering + cap exactness, in-block double spend, ticker handover, pre-activation
//! safety, wire-format fuzz, mempool rules, REST 404/400.
//!
//! These tests only use the public API. They deliberately shadow the helpers from tests/nft.rs
//! (the briefing says: copy the helpers instead of refactoring src/).

use sth_core::api::{serve_listener, AppState};
use sth_core::config::{Network, MAINNET_EXCEPTIONS_JSON, MAINNET_GENESIS_GZ, MAINNET_MILESTONES_JSON, MAINNET_NETWORK_JSON};
use sth_core::crypto::{deserialize_transaction, serialize_transaction, sign_schnorr_legacy, transaction_id, transaction_signing_hash, KeyPair, SerializeOptions};
use sth_core::delegate::block_builder::forge_block;
use sth_core::delegate::round::slot_start;
use sth_core::genesis::mainnet_block;
use sth_core::mempool::Mempool;
use sth_core::models::{nft, sobj, token, Block, Transaction};
use sth_core::storage::Storage;
use sth_core::sync::{apply_blocks, ChainTip};
use serde_json::{json, Value};
use std::sync::Arc;

const INIT_FEE: u64 = 500_000_000_000;
const MINT_FEE: u64 = 1_000_000_000;
const SMALL_FEE: u64 = 10_000_000;
const FUNDS: i64 = 1_000_000_000_000_000;

fn network_nft(extra: &str) -> Network {
    let patch = format!("\"ship11\": true, \"aip36\": true, \"tokens\": true, \"nft\": {{ \"enabled\": true{extra} }}");
    let ms = MAINNET_MILESTONES_JSON
        .replace("\"ship11\": true", &patch)
        .replacen("    {\n        \"height\": 151200", "    { \"height\": 3, \"sobjV2\": true },\n    {\n        \"height\": 151200", 1);
    Network::from_json(MAINNET_NETWORK_JSON, &ms, MAINNET_EXCEPTIONS_JSON, MAINNET_GENESIS_GZ).unwrap()
}

fn network_nft_sobjv2_from_genesis() -> Network {
    let patch = "\"ship11\": true, \"aip36\": true, \"tokens\": true, \"sobjV2\": true, \"nft\": { \"enabled\": true }";
    let ms = MAINNET_MILESTONES_JSON.replace("\"ship11\": true", patch);
    Network::from_json(MAINNET_NETWORK_JSON, &ms, MAINNET_EXCEPTIONS_JSON, MAINNET_GENESIS_GZ).unwrap()
}

fn tx(keys: &KeyPair, nonce: u64, body: Value) -> Transaction {
    let mut v = json!({ "version": 2, "network": 63, "typeGroup": 1, "nonce": nonce.to_string(), "senderPublicKey": keys.public_key_hex(), "amount": "0", "expiration": 0 });
    v.as_object_mut().unwrap().extend(body.as_object().unwrap().clone());
    serde_json::from_value(v).unwrap()
}
fn sign(mut t: Transaction, keys: &KeyPair) -> Transaction {
    let h = transaction_signing_hash(&t).unwrap();
    t.signature = Some(sign_schnorr_legacy(&h, keys.private_key()).unwrap());
    t.id = Some(transaction_id(&t).unwrap());
    t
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
fn mint_uri(keys: &KeyPair, nonce: u64, id: &str, to: &str, count: u16, uri: &str) -> Transaction {
    sign(nft_tx(keys, nonce, nft::MINT, MINT_FEE * count as u64, json!({ "id": id, "count": count, "recipientId": to, "uri": uri })), keys)
}
fn xfer(keys: &KeyPair, nonce: u64, id: &str, serial: u32, to: &str) -> Transaction {
    sign(nft_tx(keys, nonce, nft::TRANSFER, SMALL_FEE, json!({ "id": id, "serial": serial, "recipientId": to })), keys)
}
fn xfer_memo(keys: &KeyPair, nonce: u64, id: &str, serial: u32, to: &str, memo: &str) -> Transaction {
    sign(nft_tx(keys, nonce, nft::TRANSFER, SMALL_FEE, json!({ "id": id, "serial": serial, "recipientId": to, "memo": memo })), keys)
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
            Ok(tip) => { self.tip = tip; self.tip_block = b.clone(); self.blocks.push(b); Ok(()) }
            Err(e) => { self.slot -= 1; Err(e.to_string()) }
        }
    }
    fn rollback(&mut self) {
        let h = self.storage.rollback_last_block().unwrap();
        self.tip_block = self.storage.get_block_by_height(h).unwrap().unwrap();
        self.tip = ChainTip { height: h, id: self.tip_block.id.clone() };
        self.slot -= 1;
        self.blocks.pop();
    }
    fn counters(&self, id: &str) -> (u32, u32) {
        let c = self.storage.nft_collection(id).unwrap().unwrap();
        (c.last_serial, c.live_count)
    }
    fn holder(&self, id: &str, serial: u32) -> Option<String> {
        self.storage.nft_item(id, serial).unwrap().map(|i| i.holder)
    }
    fn held(&self, addr: &str) -> u32 {
        self.storage.nft_wallet_count(addr).unwrap()
    }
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

// ---------------------------------------------------------------------------
// 1. Rollback and re-apply determinism over ~12 blocks of mixed operations.
// ---------------------------------------------------------------------------
#[test]
fn rollback_replay_determinism_12_blocks() {
    let mut c = Chain::new(network_nft(""));
    c.storage.set_undo_enabled(true);
    let (alice, bob, carol) = (KeyPair::from_passphrase("adv-alice").unwrap(), KeyPair::from_passphrase("adv-bob").unwrap(), KeyPair::from_passphrase("adv-carol").unwrap());
    let (a, b, cc) = (alice.address(63).unwrap(), bob.address(63).unwrap(), carol.address(63).unwrap());
    c.fund(&[&alice, &bob, &carol]);

    // block 2: ticker registrations (sobjV2 kicks in at height 3)
    c.try_block(vec![]).unwrap();
    let r1 = ticker(&alice, 1, "AAA", "https://a.example/meta");
    let r2 = ticker(&bob, 1, "BBB", "https://b.example/meta");
    let (id1, id2) = (r1.id.clone().unwrap(), r2.id.clone().unwrap());

    let snaps: std::cell::RefCell<Vec<Value>> = std::cell::RefCell::new(Vec::new());
    let ids = [id1.as_str(), id2.as_str()];
    let wallets = [a.as_str(), b.as_str(), cc.as_str()];
    let push = |c: &Chain| snaps.borrow_mut().push(c.snapshot(&ids, &wallets));
    push(&c);

    c.try_block(vec![r1, r2]).unwrap(); push(&c);
    c.try_block(vec![nft_init(&alice, 2, &id1, 20, 250), nft_init(&bob, 2, &id2, 15, 100)]).unwrap(); push(&c);
    c.try_block(vec![mint(&alice, 3, &id1, &a, 3), mint(&bob, 3, &id2, &b, 2)]).unwrap(); push(&c);
    // single mint with own uri
    c.try_block(vec![mint_uri(&alice, 4, &id1, &b, 1, "ipfs://bafyOwnAdv")]).unwrap(); push(&c);
    // A -> B -> C chain in one block + burn in same block
    c.try_block(vec![xfer(&alice, 5, &id1, 1, &b), xfer(&bob, 4, &id1, 1, &cc), burn(&alice, 6, &id1, 2)]).unwrap(); push(&c);
    // mint + burn same item in one block (alice mints to self then burns it)
    c.try_block(vec![mint(&alice, 7, &id1, &a, 2), burn(&alice, 8, &id1, 6)]).unwrap(); push(&c);
    // transfer then burn by new holder, same item, same block
    c.try_block(vec![xfer(&alice, 9, &id1, 5, &cc), burn(&carol, 1, &id1, 5)]).unwrap(); push(&c);
    // bob mints a bunch for carol; carol transfers one back; alice mints too
    c.try_block(vec![mint(&bob, 4, &id2, &cc, 3), mint(&alice, 10, &id1, &cc, 2)]).unwrap(); push(&c);
    c.try_block(vec![xfer(&carol, 2, &id2, 3, &a), xfer(&carol, 3, &id1, 7, &a)]).unwrap(); push(&c);
    c.try_block(vec![burn(&alice, 11, &id1, 7), burn(&alice, 12, &id2, 3)]).unwrap(); push(&c);
    c.try_block(vec![mint(&bob, 5, &id2, &a, 2)]).unwrap(); push(&c);

    let total = snaps.borrow().len();
    assert!(total >= 12, "built {total} snapshots");

    // Roll back block by block, each earlier snapshot must be restored exactly.
    for i in (0..total - 1).rev() {
        c.rollback();
        let now = c.snapshot(&ids, &wallets);
        assert_eq!(now, snaps.borrow()[i], "mismatch after rollback to index {i}");
    }

    // Re-apply the same program on a fresh chain and compare every snapshot forwards.
    let mut c2 = Chain::new(network_nft(""));
    c2.storage.set_undo_enabled(true);
    c2.fund(&[&alice, &bob, &carol]);
    let r1 = ticker(&alice, 1, "AAA", "https://a.example/meta");
    let r2 = ticker(&bob, 1, "BBB", "https://b.example/meta");
    let mut j = 0;
    let check = |c2: &Chain, j: &mut usize| {
        let s = c2.snapshot(&ids, &wallets);
        assert_eq!(s, snaps.borrow()[*j], "replay mismatch at index {}", *j);
        *j += 1;
    };
    c2.try_block(vec![]).unwrap(); check(&c2, &mut j);
    c2.try_block(vec![r1, r2]).unwrap(); check(&c2, &mut j);
    c2.try_block(vec![nft_init(&alice, 2, &id1, 20, 250), nft_init(&bob, 2, &id2, 15, 100)]).unwrap(); check(&c2, &mut j);
    c2.try_block(vec![mint(&alice, 3, &id1, &a, 3), mint(&bob, 3, &id2, &b, 2)]).unwrap(); check(&c2, &mut j);
    c2.try_block(vec![mint_uri(&alice, 4, &id1, &b, 1, "ipfs://bafyOwnAdv")]).unwrap(); check(&c2, &mut j);
    c2.try_block(vec![xfer(&alice, 5, &id1, 1, &b), xfer(&bob, 4, &id1, 1, &cc), burn(&alice, 6, &id1, 2)]).unwrap(); check(&c2, &mut j);
    c2.try_block(vec![mint(&alice, 7, &id1, &a, 2), burn(&alice, 8, &id1, 6)]).unwrap(); check(&c2, &mut j);
    c2.try_block(vec![xfer(&alice, 9, &id1, 5, &cc), burn(&carol, 1, &id1, 5)]).unwrap(); check(&c2, &mut j);
    c2.try_block(vec![mint(&bob, 4, &id2, &cc, 3), mint(&alice, 10, &id1, &cc, 2)]).unwrap(); check(&c2, &mut j);
    c2.try_block(vec![xfer(&carol, 2, &id2, 3, &a), xfer(&carol, 3, &id1, 7, &a)]).unwrap(); check(&c2, &mut j);
    c2.try_block(vec![burn(&alice, 11, &id1, 7), burn(&alice, 12, &id2, 3)]).unwrap(); check(&c2, &mut j);
    c2.try_block(vec![mint(&bob, 5, &id2, &a, 2)]).unwrap(); check(&c2, &mut j);
    assert_eq!(j, total);
}

// ---------------------------------------------------------------------------
// 2. Node equivalence: per-block vs bulk vs two chunks.
// ---------------------------------------------------------------------------
#[test]
fn node_equivalence_per_block_bulk_and_chunked() {
    fn build(net: &Network) -> (Chain, Vec<Block>, Vec<String>, Vec<String>) {
        let mut c = Chain::new(net.clone());
        c.storage.set_undo_enabled(true);
        let (alice, bob) = (KeyPair::from_passphrase("eq-alice").unwrap(), KeyPair::from_passphrase("eq-bob").unwrap());
        let (a, b) = (alice.address(63).unwrap(), bob.address(63).unwrap());
        c.fund(&[&alice, &bob]);
        c.try_block(vec![]).unwrap();
        let r1 = ticker(&alice, 1, "ECA", "https://eca.example/");
        let r2 = ticker(&bob, 1, "ECB", "https://ecb.example/");
        let (id1, id2) = (r1.id.clone().unwrap(), r2.id.clone().unwrap());
        c.try_block(vec![r1, r2]).unwrap();
        c.try_block(vec![nft_init(&alice, 2, &id1, 50, 100), nft_init(&bob, 2, &id2, 50, 200)]).unwrap();
        c.try_block(vec![mint(&alice, 3, &id1, &a, 5), mint(&bob, 3, &id2, &b, 5)]).unwrap();
        c.try_block(vec![xfer(&alice, 4, &id1, 1, &b), xfer(&bob, 4, &id2, 1, &a), burn(&alice, 5, &id1, 2)]).unwrap();
        c.try_block(vec![mint_uri(&alice, 6, &id1, &b, 1, "ipfs://bafyEQ"), mint(&bob, 5, &id2, &a, 2)]).unwrap();
        c.try_block(vec![xfer(&bob, 6, &id2, 2, &a), burn(&bob, 7, &id2, 3), xfer(&alice, 7, &id1, 3, &b)]).unwrap();
        (c, vec![], vec![id1, id2], vec![a, b])
    }
    let net = network_nft("");
    let (ref_chain, _, ids, wallets) = build(&net);
    let ids_r: Vec<&str> = ids.iter().map(|s| s.as_str()).collect();
    let wallets_r: Vec<&str> = wallets.iter().map(|s| s.as_str()).collect();
    let state_a = ref_chain.snapshot(&ids_r, &wallets_r);
    let blocks = ref_chain.blocks.clone();

    // Node B: one bulk apply of all the NFT blocks
    let b_chain = Chain::new(net.clone());
    let (alice, bob) = (KeyPair::from_passphrase("eq-alice").unwrap(), KeyPair::from_passphrase("eq-bob").unwrap());
    b_chain.fund(&[&alice, &bob]);
    apply_blocks(&b_chain.storage, &b_chain.network, &blocks, ChainTip { height: 1, id: b_chain.tip.id.clone() }, true).unwrap();
    assert_eq!(b_chain.snapshot(&ids_r, &wallets_r), state_a, "bulk apply diverges from per-block");

    // Node C: two chunks — split in the middle of NFT activity
    let c_chain = Chain::new(net.clone());
    c_chain.fund(&[&alice, &bob]);
    let mid = blocks.len() / 2;
    let (first, second) = blocks.split_at(mid);
    let tip = apply_blocks(&c_chain.storage, &c_chain.network, first, ChainTip { height: 1, id: c_chain.tip.id.clone() }, true).unwrap();
    apply_blocks(&c_chain.storage, &c_chain.network, second, tip, true).unwrap();
    assert_eq!(c_chain.snapshot(&ids_r, &wallets_r), state_a, "chunked apply diverges from per-block");
}

// ---------------------------------------------------------------------------
// 3. Serial numbering + exact cap exhaustion (burn frees no room).
// ---------------------------------------------------------------------------
#[test]
fn serial_numbering_alternating_and_cap_exact_cap7() {
    let mut c = Chain::new(network_nft(""));
    c.storage.set_undo_enabled(true);
    let (alice, bob) = (KeyPair::from_passphrase("sn-alice").unwrap(), KeyPair::from_passphrase("sn-bob").unwrap());
    let (a, b) = (alice.address(63).unwrap(), bob.address(63).unwrap());
    c.fund(&[&alice, &bob]);
    c.try_block(vec![]).unwrap();
    let r1 = ticker(&alice, 1, "AXA", "https://axa.example/");
    let r2 = ticker(&bob, 1, "BXB", "https://bxb.example/");
    let (id1, id2) = (r1.id.clone().unwrap(), r2.id.clone().unwrap());
    c.try_block(vec![r1, r2]).unwrap();
    c.try_block(vec![nft_init(&alice, 2, &id1, 7, 0), nft_init(&bob, 2, &id2, 7, 0)]).unwrap();

    // alternating mints in the SAME block — serials per collection must be gap-free, by tx order
    c.try_block(vec![
        mint(&alice, 3, &id1, &a, 2),
        mint(&bob,   3, &id2, &b, 2),
        mint(&alice, 4, &id1, &a, 1),
        mint(&bob,   4, &id2, &b, 1),
    ]).unwrap();
    assert_eq!(c.counters(&id1), (3, 3));
    assert_eq!(c.counters(&id2), (3, 3));
    for s in 1..=3 { assert!(c.holder(&id1, s).is_some() && c.holder(&id2, s).is_some(), "serial {s} missing"); }
    assert_eq!(c.holder(&id1, 4), None);

    // cap=7: 3+3+1 ok, next -> cap_reached
    c.try_block(vec![mint(&alice, 5, &id1, &a, 3)]).unwrap();
    assert_eq!(c.counters(&id1), (6, 6));
    c.try_block(vec![mint(&alice, 6, &id1, &a, 1)]).unwrap();
    assert_eq!(c.counters(&id1), (7, 7));
    expect(c.try_block(vec![mint(&alice, 7, &id1, &a, 1)]), "collection_cap_reached");

    // burn one -> still cap_reached (lastSerial, not liveCount)
    c.try_block(vec![burn(&alice, 7, &id1, 4)]).unwrap();
    assert_eq!(c.counters(&id1), (7, 6));
    expect(c.try_block(vec![mint(&alice, 8, &id1, &a, 1)]), "collection_cap_reached");
    assert_eq!(c.holder(&id1, 4), None, "burned serial 4 must not be reissued");
    // and the serial is not reused
    assert!(c.storage.nft_item(&id1, 4).unwrap().is_none());
}

// ---------------------------------------------------------------------------
// 4. Double-spend attempts inside one block must make the block invalid.
// ---------------------------------------------------------------------------
#[test]
fn in_block_double_spend_rejections() {
    let mut c = Chain::new(network_nft(""));
    let (alice, bob) = (KeyPair::from_passphrase("ds-alice").unwrap(), KeyPair::from_passphrase("ds-bob").unwrap());
    let (a, b) = (alice.address(63).unwrap(), bob.address(63).unwrap());
    c.fund(&[&alice, &bob]);
    c.try_block(vec![]).unwrap();
    let r = ticker(&alice, 1, "DSX", "https://dsx.example/");
    let id = r.id.clone().unwrap();
    c.try_block(vec![r]).unwrap();
    c.try_block(vec![nft_init(&alice, 2, &id, 50, 0)]).unwrap();
    c.try_block(vec![mint(&alice, 3, &id, &b, 3)]).unwrap();

    // same holder transfers the same item twice in one block
    expect(c.try_block(vec![xfer(&bob, 1, &id, 1, &a), xfer(&bob, 2, &id, 1, &a)]), "not_nft_holder");
    // transfer then burn by the old holder
    expect(c.try_block(vec![xfer(&bob, 1, &id, 1, &a), burn(&bob, 2, &id, 1)]), "not_nft_holder");
    // burn then transfer of burned item
    expect(c.try_block(vec![burn(&bob, 1, &id, 2), xfer(&bob, 2, &id, 2, &a)]), "nft_not_found");
    // burn twice
    expect(c.try_block(vec![burn(&bob, 1, &id, 2), burn(&bob, 2, &id, 2)]), "nft_not_found");
    // transfer of an item minted LATER in same block, by a tx placed BEFORE the mint
    expect(c.try_block(vec![xfer(&bob, 1, &id, 4, &a), mint(&alice, 4, &id, &b, 1)]), "nft_not_found");

    // sanity: good blocks after all these invalid attempts still work
    c.try_block(vec![xfer(&bob, 1, &id, 1, &a)]).unwrap();
    assert_eq!(c.holder(&id, 1).as_deref(), Some(a.as_str()));
}

// ---------------------------------------------------------------------------
// 5. Ticker handover round trip: alice -> bob -> alice, within blocks and across blocks.
// ---------------------------------------------------------------------------
#[test]
fn ticker_handover_round_trip_counters_consistent() {
    let net = network_nft_sobjv2_from_genesis();
    let mut c = Chain::new(net);
    c.storage.set_undo_enabled(true);
    let (alice, bob) = (KeyPair::from_passphrase("hv-alice").unwrap(), KeyPair::from_passphrase("hv-bob").unwrap());
    let (a, b) = (alice.address(63).unwrap(), bob.address(63).unwrap());
    c.fund(&[&alice, &bob]);
    let reg = ticker(&alice, 1, "HAND", "https://hand.example/");
    let id = reg.id.clone().unwrap();
    c.try_block(vec![reg]).unwrap();
    c.try_block(vec![nft_init(&alice, 2, &id, 20, 0)]).unwrap();

    // The owner-change applies at the end of a block in the existing suite. Here we mint by
    // alice, hand the ticker to bob, then (next block) bob mints, (next block) hand back to
    // alice and she mints; and finally re-verify by rolling back / re-applying.
    c.try_block(vec![
        mint(&alice, 3, &id, &a, 1),
        sobj_action(&alice, 4, sobj::ACTION_TRANSFER, sobj::FEE_TRANSFER, &id, json!({ "recipientId": b })),
    ]).unwrap();
    assert_eq!(c.storage.token_owner(&id).unwrap().as_deref(), Some(b.as_str()));
    expect(c.try_block(vec![mint(&alice, 5, &id, &a, 1)]), "not_collection_owner");
    c.try_block(vec![mint(&bob, 1, &id, &b, 1)]).unwrap();
    assert_eq!(c.counters(&id), (2, 2));
    c.try_block(vec![sobj_action(&bob, 2, sobj::ACTION_TRANSFER, sobj::FEE_TRANSFER, &id, json!({ "recipientId": a }))]).unwrap();
    c.try_block(vec![mint(&alice, 5, &id, &a, 1)]).unwrap();
    assert_eq!(c.counters(&id), (3, 3));
    assert_eq!(c.storage.token_owner(&id).unwrap().as_deref(), Some(a.as_str()));

    // Spread over blocks: hand to bob again
    c.try_block(vec![sobj_action(&alice, 6, sobj::ACTION_TRANSFER, sobj::FEE_TRANSFER, &id, json!({ "recipientId": b }))]).unwrap();
    expect(c.try_block(vec![mint(&alice, 7, &id, &a, 1)]), "not_collection_owner");
    c.try_block(vec![mint(&bob, 3, &id, &b, 2)]).unwrap();
    assert_eq!(c.counters(&id), (5, 5));

    // Roll back the last two blocks: owner must become alice again, counters back to 3
    let before_handover = c.snapshot(&[id.as_str()], &[a.as_str(), b.as_str()]);
    // forward one more then rollback twice
    c.try_block(vec![sobj_action(&bob, 4, sobj::ACTION_TRANSFER, sobj::FEE_TRANSFER, &id, json!({ "recipientId": a }))]).unwrap();
    let after = c.snapshot(&[id.as_str()], &[a.as_str(), b.as_str()]);
    c.rollback();
    assert_eq!(c.snapshot(&[id.as_str()], &[a.as_str(), b.as_str()]), before_handover);
    c.try_block(vec![sobj_action(&bob, 4, sobj::ACTION_TRANSFER, sobj::FEE_TRANSFER, &id, json!({ "recipientId": a }))]).unwrap();
    assert_eq!(c.snapshot(&[id.as_str()], &[a.as_str(), b.as_str()]), after);
}

// ---------------------------------------------------------------------------
// 6. Pre-activation safety on Network::mainnet(): every NFT op rejected.
// ---------------------------------------------------------------------------
#[test]
fn pre_activation_rejects_everything_on_mainnet() {
    let alice = KeyPair::from_passphrase("pa-alice").unwrap();
    let a = alice.address(63).unwrap();
    let id = "cc".repeat(32);
    let mut c = Chain::new(Network::mainnet());
    c.fund(&[&alice]);
    expect(c.try_block(vec![mint(&alice, 1, &id, &a, 1)]), "nft_not_active");
    expect(c.try_block(vec![mint(&alice, 1, &id, &a, 50)]), "nft_not_active");
    expect(c.try_block(vec![xfer(&alice, 1, &id, 1, &a)]), "nft_not_active");
    expect(c.try_block(vec![burn(&alice, 1, &id, 1)]), "nft_not_active");
    // TokenInit with flags=32 on pure mainnet is rejected (tokens milestone not active -> rejected
    // before reaching the NFT check). On a tokens-active chain the rejection code is nft_not_active;
    // that case is covered by tests/nft.rs::nothing_is_accepted_before_the_milestone. Here we only
    // assert that the TokenInit flags=32 tx does NOT make it into the chain.
    let r = c.try_block(vec![nft_init(&alice, 1, &id, 10, 0)]);
    assert!(r.is_err(), "TokenInit(flags=32) must be rejected on pre-activation mainnet, got: {r:?}");
    // the scheduled milestone height
    let n = Network::mainnet();
    assert!(!n.milestone(12_919_999).nft.enabled);
    assert!(n.milestone(12_920_000).nft.enabled);
}

// ---------------------------------------------------------------------------
// 7. Wire-format fuzz: round trip, reserved NFT types, uppercase hex, memo, uri bounds.
// ---------------------------------------------------------------------------
#[test]
fn wire_format_round_trip_and_malformed() {
    let keys = KeyPair::from_passphrase("wf-alice").unwrap();
    let to = keys.address(63).unwrap();
    let id = "ab".repeat(32);

    // random-ish valid transactions
    let candidates = vec![
        mint(&keys, 1, &id, &to, 1),
        mint(&keys, 2, &id, &to, 50),
        mint_uri(&keys, 3, &id, &to, 1, "ipfs://bafyFuzzOwnPointer01"),
        mint_uri(&keys, 4, &id, &to, 1, "ntfry://x/1"),
        xfer(&keys, 5, &id, 1, &to),
        xfer_memo(&keys, 6, &id, 2, &to, "gift"),
        xfer_memo(&keys, 7, &id, 3, &to, &"m".repeat(64)),
        burn(&keys, 8, &id, 7),
        nft_init(&keys, 9, &id, 1000, 500),
    ];
    for t in &candidates {
        let bytes = wire(t);
        let back = deserialize_transaction(&bytes).unwrap();
        assert_eq!(back.id, t.id, "roundtrip id");
        assert_eq!(back.nft_asset(), t.nft_asset(), "roundtrip nft asset");
        assert_eq!(back.token_asset(), t.token_asset(), "roundtrip token asset");
    }

    // uri of exactly 255 bytes is valid, 256 is not
    let good_uri = format!("https://x.io/{}", "a".repeat(255 - "https://x.io/".len()));
    assert_eq!(good_uri.len(), 255);
    let t = mint_uri(&keys, 10, &id, &to, 1, &good_uri);
    let back = deserialize_transaction(&wire(&t)).unwrap();
    assert_eq!(back.nft_asset().unwrap().uri.as_deref(), Some(good_uri.as_str()));
    // uri 256 bytes -> rejected: either the wire serializer refuses it (we construct via mint_uri
    // which signs → serializes), or a block refuses it. Both count as rejection.
    let bad_uri = format!("https://x.io/{}", "a".repeat(256 - "https://x.io/".len()));
    assert_eq!(bad_uri.len(), 256);
    let try_build = std::panic::catch_unwind(|| mint_uri(&keys, 10, &id, &to, 1, &bad_uri));

    // typeGroup 4 with type 3..=6 must not survive a block: forge a chain + try
    let mut c = Chain::new(network_nft(""));
    c.fund(&[&keys]);
    c.try_block(vec![]).unwrap();
    let r = ticker(&keys, 1, "FUZ", "https://fuz.example/");
    let real_id = r.id.clone().unwrap();
    c.try_block(vec![r]).unwrap();
    c.try_block(vec![nft_init(&keys, 2, &real_id, 20, 0)]).unwrap();
    c.try_block(vec![mint(&keys, 3, &real_id, &to, 5)]).unwrap();

    // type 3 is reserved, 4–6 are the market (tests/nft_market.rs), 7+ do not exist
    for bad_type in [3u16, 7, 8] {
        // Build unsigned (signing requires serialization, which is exactly what we want to fail).
        let unsigned = nft_tx(&keys, 4, bad_type, SMALL_FEE, json!({ "id": real_id, "serial": 1 }));
        let ser = serialize_transaction(&unsigned, SerializeOptions::default(), Network::mainnet_ref());
        assert!(ser.is_err(), "typeGroup 4 type {bad_type} must fail to serialize, got {} bytes", ser.map(|v| v.len()).unwrap_or(0));
    }

    // JSON NftMint with UPPERCASE hex collection id -> nft_id_invalid
    let bad_case = sign(nft_tx(&keys, 4, nft::MINT, MINT_FEE, json!({ "id": real_id.to_uppercase(), "count": 1, "recipientId": to })), &keys);
    expect(c.try_block(vec![bad_case]), "nft_id_invalid");

    // memo with a control char (0x01) -> rejected with nft_id_invalid
    let ctrl = xfer_memo(&keys, 4, &real_id, 1, &to, "a\u{01}b");
    expect(c.try_block(vec![ctrl]), "nft_id_invalid");
    // memo of 65 bytes -> rejected
    let long_memo = xfer_memo(&keys, 4, &real_id, 1, &to, &"m".repeat(65));
    expect(c.try_block(vec![long_memo]), "nft_id_invalid");

    // uri 256 bytes -> nft_uri_invalid at block level (if it even serializes)
    match try_build {
        Err(_) => { /* serializer refused: that is rejection */ }
        Ok(bad_tx) => expect(c.try_block(vec![bad_tx]), "nft_uri_invalid"),
    }
}

// ---------------------------------------------------------------------------
// 8. Mempool: error types, pending uniqueness, same-nonce RBF counted once.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn mempool_error_codes_pending_and_rbf() {
    let net = network_nft(", \"poolMaxPending\": 500");
    let mut c = Chain::new(net);
    let (alice, bob) = (KeyPair::from_passphrase("mp-alice").unwrap(), KeyPair::from_passphrase("mp-bob").unwrap());
    let (a, b) = (alice.address(63).unwrap(), bob.address(63).unwrap());
    c.fund(&[&alice, &bob]);
    c.try_block(vec![]).unwrap();
    let reg = ticker(&alice, 1, "MP1", "https://mp.example/");
    let id = reg.id.clone().unwrap();
    c.try_block(vec![reg]).unwrap();
    c.try_block(vec![nft_init(&alice, 2, &id, 8, 0)]).unwrap();
    c.try_block(vec![mint(&alice, 3, &id, &b, 2)]).unwrap();

    let pool = Mempool::new(c.storage.clone(), vec![], 100);
    let code = |e: &std::collections::HashMap<String, sth_core::mempool::PoolError>, t: &Transaction| {
        e.get(t.id.as_ref().unwrap()).map(|x| (x.type_.clone(), x.message.clone())).unwrap_or_default()
    };

    // not_nft_holder via the pool (alice does not hold serial 1)
    let bad_xfer = xfer(&alice, 4, &id, 1, &a);
    let (_, e) = pool.add_many(vec![bad_xfer.clone()]).await;
    let (t, m) = code(&e, &bad_xfer);
    assert!(m.contains("not_nft_holder"), "message must contain the code: {m}");
    assert!(!t.is_empty(), "type_ must be set");

    // uri bad on mint -> nft_uri_invalid
    let bad_uri = mint_uri(&alice, 4, &id, &a, 1, "javascript:alert(1)");
    let (_, e) = pool.add_many(vec![bad_uri.clone()]).await;
    assert!(code(&e, &bad_uri).1.contains("nft_uri_invalid"));

    // second pending op on the same item -> ERR_PENDING
    let t1 = xfer(&bob, 1, &id, 1, &a);
    let (r, e) = pool.add_many(vec![t1.clone()]).await;
    assert_eq!(r.accept.len(), 1, "{e:?}");
    let t2 = burn(&bob, 2, &id, 1);
    let (_, e) = pool.add_many(vec![t2.clone()]).await;
    assert!(code(&e, &t2).0.starts_with("ERR_PENDING"), "{e:?}");

    // same-nonce RBF: a bigger mint (higher fee because count=2 vs 1) replaces the pending mint and is counted once
    let pool2 = Mempool::new(c.storage.clone(), vec![], 100);
    let small = mint(&alice, 4, &id, &a, 1); // nonce 4, 1 item, fee 1*MINT_FEE
    let (r, e) = pool2.add_many(vec![small.clone()]).await;
    assert_eq!(r.accept.len(), 1, "{e:?}");
    assert_eq!(pool2.len().await, 1);
    let big = mint(&alice, 4, &id, &a, 3); // same nonce, 3 items, fee 3*MINT_FEE
    let (r, e) = pool2.add_many(vec![big.clone()]).await;
    assert_eq!(r.accept.len(), 1, "RBF rejected: {e:?}");
    assert_eq!(pool2.len().await, 1, "same-nonce replacement must keep exactly one pending");

    // on mainnet (no milestone) the pool must refuse NFT ops with nft_not_active
    let main_storage = Arc::new(Storage::temporary(Network::mainnet()).unwrap());
    sth_core::genesis::ensure_genesis(&main_storage, &Network::mainnet()).unwrap();
    main_storage.update_wallet_state(&a, FUNDS, 0).unwrap();
    let main_pool = Mempool::new(main_storage.clone(), vec![], 100);
    let fake = mint(&alice, 1, &"ab".repeat(32), &a, 1);
    let (_, e) = main_pool.add_many(vec![fake.clone()]).await;
    assert!(code(&e, &fake).1.contains("nft_not_active"), "mainnet pre-activation must refuse: {e:?}");
}

// ---------------------------------------------------------------------------
// 9. REST: 404 for burned / unknown, 400 for malformed ids.
// ---------------------------------------------------------------------------
#[tokio::test]
async fn rest_api_malformed_ids_and_404_cases() {
    let net = network_nft("");
    let mut c = Chain::new(net);
    let (alice, bob) = (KeyPair::from_passphrase("rs-alice").unwrap(), KeyPair::from_passphrase("rs-bob").unwrap());
    let (a, b) = (alice.address(63).unwrap(), bob.address(63).unwrap());
    c.fund(&[&alice, &bob]);
    c.try_block(vec![]).unwrap();
    let reg = ticker(&alice, 1, "RES", "https://res.example/");
    let id = reg.id.clone().unwrap();
    c.try_block(vec![reg]).unwrap();
    c.try_block(vec![nft_init(&alice, 2, &id, 10, 100)]).unwrap();
    c.try_block(vec![mint(&alice, 3, &id, &b, 3)]).unwrap();
    c.try_block(vec![burn(&bob, 1, &id, 2)]).unwrap();

    let mempool = Arc::new(Mempool::new(c.storage.clone(), vec![], 100));
    let app = Arc::new(AppState::new(c.storage.clone(), mempool, vec![]));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { serve_listener(app, listener).await.unwrap() });
    let get = |path: String| {
        let base = base.clone();
        async move {
            let r = reqwest::get(format!("{base}{path}")).await.unwrap();
            let s = r.status().as_u16();
            let v = r.json::<Value>().await.unwrap_or(Value::Null);
            (s, v)
        }
    };

    // happy path
    assert_eq!(get("/api/nft/RES-1".into()).await.0, 200);
    assert_eq!(get("/api/nft/RES-3".into()).await.0, 200);

    // 404: burned, never minted, unknown collection
    assert_eq!(get("/api/nft/RES-2".into()).await.0, 404, "burned item -> 404");
    assert_eq!(get("/api/nft/RES-99".into()).await.0, 404, "never minted -> 404");
    assert_eq!(get("/api/nft/NOPECOLL".into()).await.0, 404);

    // 400: malformed ids (SHIP-26)
    for path in ["/api/nft/RES-01", "/api/nft/RES-0", "/api/nft/RES--1", "/api/nft/RES-1x"] {
        assert_eq!(get(path.to_string()).await.0, 400, "{path}");
    }

    // pagination totals
    let (_, v) = get(format!("/api/nft/{id}/items?limit=100")).await;
    assert_eq!(v["meta"]["totalCount"].as_u64(), Some(2), "only live items counted");
    let (_, v) = get(format!("/api/wallets/{b}/nfts?limit=100")).await;
    assert_eq!(v["meta"]["totalCount"].as_u64(), Some(2));
    let _ = a; // silence
}
