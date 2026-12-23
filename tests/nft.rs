//! Author: TechnoL0g
//! SHIP-26 native NFT (typeGroup 4): wire format + measured sizes, activation gate, collection / item lifecycle,
//! every error code, limits (block, wallet, pool), rollback and re-sync invariants, REST API.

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
fn mint_uri(keys: &KeyPair, nonce: u64, id: &str, to: &str, count: u16, uri: &str) -> Transaction {
    sign(nft_tx(keys, nonce, nft::MINT, MINT_FEE * count as u64, json!({ "id": id, "count": count, "recipientId": to, "uri": uri })), keys)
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
    /// (lastSerial, liveCount) of a collection.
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

#[test]
fn wire_format_measured_sizes_and_round_trip() {
    let keys = KeyPair::from_passphrase("alice").unwrap();
    let second = KeyPair::from_passphrase("alice second").unwrap();
    let id = "ab".repeat(32);
    let to = "SSU6TvycebBMTvc8WHiKTfG9xmX1QSniZu";
    let one = mint(&keys, 1, &id, to, 1);
    let pack = mint(&keys, 1, &id, to, 50);
    let own = mint_uri(&keys, 1, &id, to, 1, "ipfs://bafybeigdyrzt5sfp7udm7hu76uh7y26nf3efuylqabf3oclgtqy55fbzdi");
    let memo = sign(nft_tx(&keys, 1, nft::TRANSFER, SMALL_FEE, json!({ "id": id, "serial": 7, "recipientId": to, "memo": "gift" })), &keys);
    let init = nft_init(&keys, 1, &id, 10_000, 500);
    let bytes = wire(&pack);
    assert_eq!(&bytes[3..7], &4u32.to_le_bytes(), "typeGroup 4");
    assert_eq!(&bytes[7..9], &0u16.to_le_bytes(), "type 0 = mint");
    let payload = &bytes[59..];
    assert_eq!((&payload[..32], &payload[32..34], payload[55]), (&[0xab; 32][..], &50u16.to_le_bytes()[..], 0u8), "collection, count, uri length");

    // measured sizes (SHIP-26 "Sizes" table): header 59 + payload + Schnorr signature 64
    assert_eq!((wire(&one).len(), bytes.len()), (179, 179), "mint: one item and a pack of 50 are the same size");
    assert_eq!(wire(&own).len(), 179 + 66, "own pointer adds its length");
    assert_eq!(wire(&xfer(&keys, 1, &id, 7, to)).len(), 181);
    assert_eq!(wire(&memo).len(), 185);
    assert_eq!(wire(&burn(&keys, 1, &id, 7)).len(), 159);
    assert_eq!(wire(&init).len(), 175, "TokenInit + u16 royalty");
    let with_second = sign2(nft_tx(&keys, 1, nft::MINT, MINT_FEE * 50, json!({ "id": id, "count": 50, "recipientId": to })), &keys, Some(&second));
    assert_eq!(wire(&with_second).len(), 243, "legacy second signature adds 64 bytes");

    for t in [one, pack, own, memo, xfer(&keys, 1, &id, 7, to), burn(&keys, 1, &id, 7), with_second] {
        let back = deserialize_transaction(&wire(&t)).unwrap();
        assert_eq!((back.nft_asset(), back.id.clone()), (t.nft_asset(), t.id.clone()));
    }
    let back = deserialize_transaction(&wire(&init)).unwrap();
    assert_eq!((back.token_asset(), back.id.clone()), (init.token_asset(), init.id.clone()));
    assert_eq!(back.token_asset().unwrap().royalty_bps, Some(500));
}

#[test]
fn nothing_is_accepted_before_the_milestone() {
    let alice = KeyPair::from_passphrase("alice").unwrap();
    let a = alice.address(63).unwrap();
    let id = "ab".repeat(32);
    let mut c = Chain::new(Network::mainnet());
    c.fund(&[&alice]);
    expect(c.try_block(vec![mint(&alice, 1, &id, &a, 1)]), "nft_not_active");
    expect(c.try_block(vec![burn(&alice, 1, &id, 1)]), "nft_not_active");
    // tokens are live, NFT is not: the flag is refused with the NFT code
    let ms = MAINNET_MILESTONES_JSON.replace("\"ship11\": true", "\"ship11\": true, \"aip36\": true, \"tokens\": true");
    let mut c = Chain::new(Network::from_json(MAINNET_NETWORK_JSON, &ms, MAINNET_EXCEPTIONS_JSON, MAINNET_GENESIS_GZ).unwrap());
    c.fund(&[&alice]);
    let reg = ticker(&alice, 1, "CAT", "QmV1a2b3c4d5e6f7g8h9");
    c.try_block(vec![reg.clone()]).unwrap();
    expect(c.try_block(vec![nft_init(&alice, 2, reg.id.as_ref().unwrap(), 100, 0)]), "nft_not_active");
    expect(c.try_block(vec![mint(&alice, 2, reg.id.as_ref().unwrap(), &a, 1)]), "nft_not_active");
    // mainnet schedule
    let n = Network::mainnet();
    assert!(!n.milestone(12_919_999).nft.enabled && n.milestone(12_920_000).nft.enabled);
}

#[test]
fn collection_and_item_lifecycle_with_every_error_code() {
    let mut c = Chain::new(network_nft(""));
    let (alice, bob, carol) = (KeyPair::from_passphrase("alice").unwrap(), KeyPair::from_passphrase("bob").unwrap(), KeyPair::from_passphrase("carol").unwrap());
    let (a, b, cc) = (alice.address(63).unwrap(), bob.address(63).unwrap(), carol.address(63).unwrap());
    c.fund(&[&alice, &bob, &carol]);

    // height 2 (legacy sObject names): a ticker with a hyphen exists on chain but can never become a collection
    let hyphen = ticker(&alice, 1, "MY-CATS", "QmV1a2b3c4d5e6f7g8h9");
    c.try_block(vec![hyphen.clone()]).unwrap();
    let reg = ticker(&alice, 2, "CAT", "https://cats.example/meta");
    let coin = ticker(&bob, 1, "COIN", "https://coin.example");
    c.try_block(vec![reg.clone(), coin.clone()]).unwrap();
    let (id, hyphen_id, coin_id) = (reg.id.clone().unwrap(), hyphen.id.clone().unwrap(), coin.id.clone().unwrap());

    // ---- nft-init
    expect(c.try_block(vec![nft_init(&alice, 3, &hyphen_id, 100, 0)]), "nft_ticker_invalid");
    for bad in [
        json!({ "id": id, "decimals": 2, "flags": 32, "initialSupply": "0", "supplyCap": "100", "royaltyBps": 0 }),
        json!({ "id": id, "decimals": 0, "flags": 33, "initialSupply": "0", "supplyCap": "100", "royaltyBps": 0 }),
        json!({ "id": id, "decimals": 0, "flags": 32, "initialSupply": "1", "supplyCap": "100", "royaltyBps": 0 }),
        json!({ "id": id, "decimals": 0, "flags": 32, "initialSupply": "0", "supplyCap": "0", "royaltyBps": 0 }),
        json!({ "id": id, "decimals": 0, "flags": 32, "initialSupply": "0", "supplyCap": "10001", "royaltyBps": 0 }),
        json!({ "id": id, "decimals": 0, "flags": 32, "initialSupply": "0", "supplyCap": "100", "royaltyBps": 501 }),
        json!({ "id": id, "decimals": 0, "flags": 32, "initialSupply": "0", "supplyCap": "100" }),
        json!({ "id": id, "decimals": 0, "flags": 3, "initialSupply": "5", "supplyCap": "100", "royaltyBps": 10 }),
    ] {
        expect(c.try_block(vec![init_raw(&alice, 3, bad)]), "nft_init_invalid");
    }
    expect(c.try_block(vec![nft_init(&bob, 2, &id, 100, 0)]), "TokenNotSmartObjectOwnerError");
    expect(c.try_block(vec![mint(&alice, 3, &id, &a, 1)]), "nft_not_found");
    let (burn_addr, forger) = (c.network.burn_address.clone(), c.forger.address(63).unwrap());
    let bal = |c: &Chain, a: &str| c.storage.get_wallet(a).unwrap().map(|w| w.balance).unwrap_or(0);
    let (burn_before, forger_before, alice_before) = (bal(&c, &burn_addr), bal(&c, &forger), bal(&c, &a));
    c.try_block(vec![nft_init(&alice, 3, &id, 5, 250)]).unwrap();
    assert_eq!((bal(&c, &burn_addr) - burn_before, bal(&c, &forger) - forger_before, alice_before - bal(&c, &a)), ((INIT_FEE / 2) as i64, (INIT_FEE / 2) as i64, INIT_FEE as i64), "5000 STH, half burned");
    let col = c.storage.nft_collection(&id).unwrap().unwrap();
    assert_eq!((col.cap, col.royalty_bps, col.last_serial, col.live_count), (5, 250, 0, 0));
    let st = c.storage.token_state(&id).unwrap().unwrap();
    assert_eq!((st.flags, st.decimals, st.supply, st.owner.as_str()), (token::FLAG_NFT, 0, 0, a.as_str()));
    expect(c.try_block(vec![nft_init(&alice, 4, &id, 5, 250)]), "TokenAlreadyInitializedError");
    // an ordinary token next to it
    c.try_block(vec![init_raw(&bob, 2, json!({ "id": coin_id, "decimals": 2, "flags": 3, "initialSupply": "1000", "supplyCap": "10000" }))]).unwrap();
    assert!(c.storage.nft_collection(&coin_id).unwrap().is_none());

    // ---- fungible operations on a collection
    let tok = |keys: &KeyPair, nonce: u64, type_: u16, fee: u64, asset: Value| sign(tx(keys, nonce, json!({ "typeGroup": 3, "type": type_, "fee": fee.to_string(), "asset": { "token": asset } })), keys);
    expect(c.try_block(vec![tok(&alice, 4, token::TRANSFER, 10_000_000, json!({ "id": id, "transfers": [{ "recipientId": b, "amount": "1" }] }))]), "fungible_op_on_nft");
    expect(c.try_block(vec![tok(&alice, 4, token::MINT, 100_000_000, json!({ "id": id, "amount": "1", "recipientId": b }))]), "fungible_op_on_nft");
    expect(c.try_block(vec![tok(&alice, 4, token::BURN, 10_000_000, json!({ "id": id, "amount": "1" }))]), "fungible_op_on_nft");
    // …and NFT operations on an ordinary token
    expect(c.try_block(vec![mint(&bob, 3, &coin_id, &b, 1)]), "nft_not_found");

    // ---- mint
    expect(c.try_block(vec![mint(&bob, 3, &id, &b, 1)]), "not_collection_owner");
    expect(c.try_block(vec![mint(&alice, 4, &id, &b, 0)]), "mint_count_invalid");
    expect(c.try_block(vec![mint(&alice, 4, &id, &b, 51)]), "mint_count_invalid");
    expect(c.try_block(vec![mint(&alice, 4, &id, &b, 6)]), "collection_cap_reached");
    expect(c.try_block(vec![sign(nft_tx(&alice, 4, nft::MINT, MINT_FEE, json!({ "id": id, "count": 2, "recipientId": b })), &alice)]), "StaticFeeMismatchError");
    for (count, uri) in [(1, "javascript:alert(1)"), (1, "data:text/html,x"), (1, "http://x.io/1"), (1, "https://x.io/a b"), (1, "https://x.io/\u{e9}"), (2, "https://x.io/1")] {
        expect(c.try_block(vec![mint_uri(&alice, 4, &id, &b, count, uri)]), "nft_uri_invalid");
    }
    expect(c.try_block(vec![sign(nft_tx(&alice, 4, nft::MINT, MINT_FEE, json!({ "id": id.to_uppercase(), "count": 1, "recipientId": b })), &alice)]), "nft_id_invalid");
    expect(c.try_block(vec![sign(nft_tx(&alice, 4, nft::TRANSFER, SMALL_FEE, json!({ "id": id, "serial": 0, "recipientId": b })), &alice)]), "nft_id_invalid");

    // serials follow the transaction order inside the block: #1,#2 → bob, #3 → carol (own pointer)
    let alice_before = bal(&c, &a);
    c.try_block(vec![mint(&alice, 4, &id, &b, 2), mint_uri(&alice, 5, &id, &cc, 1, "ipfs://bafyOwnPointer")]).unwrap();
    assert_eq!(alice_before - bal(&c, &a), 3 * MINT_FEE as i64, "10 STH per item");
    assert_eq!(c.counters(&id), (3, 3));
    assert_eq!((c.holder(&id, 1), c.holder(&id, 2), c.holder(&id, 3), c.holder(&id, 4)), (Some(b.clone()), Some(b.clone()), Some(cc.clone()), None));
    assert_eq!((c.held(&b), c.held(&cc), c.held(&a)), (2, 1, 0));
    let item3 = c.storage.nft_item(&id, 3).unwrap().unwrap();
    assert_eq!((item3.uri.as_deref(), item3.minted), (Some("ipfs://bafyOwnPointer"), c.tip.height));
    assert_eq!(c.storage.token_state(&id).unwrap().unwrap().supply, 0, "the fungible supply of a collection stays 0");

    // ---- transfer / burn
    expect(c.try_block(vec![xfer(&alice, 6, &id, 1, &a)]), "not_nft_holder");
    expect(c.try_block(vec![burn(&carol, 1, &id, 1)]), "not_nft_holder");
    expect(c.try_block(vec![xfer(&bob, 3, &id, 4, &a)]), "nft_not_found");
    expect(c.try_block(vec![xfer(&bob, 3, &"cd".repeat(32), 1, &a)]), "nft_not_found");
    // two transfers of one item in a block: the second sender is no longer the holder
    expect(c.try_block(vec![xfer(&bob, 3, &id, 1, &cc), xfer(&bob, 4, &id, 1, &a)]), "not_nft_holder");
    // …but a chain bob → carol → alice inside one block is fine
    c.storage.set_undo_enabled(true);
    let before = c.snapshot(&[&id], &[&a, &b, &cc]);
    c.try_block(vec![xfer(&bob, 3, &id, 1, &cc), xfer(&carol, 1, &id, 1, &a), burn(&bob, 4, &id, 2)]).unwrap();
    assert_eq!((c.holder(&id, 1), c.holder(&id, 2)), (Some(a.clone()), None));
    assert_eq!(c.counters(&id), (3, 2), "a burn lowers liveCount only");
    assert_eq!((c.held(&a), c.held(&b), c.held(&cc)), (1, 0, 1));
    expect(c.try_block(vec![xfer(&bob, 5, &id, 2, &a)]), "nft_not_found");
    let after = c.snapshot(&[&id], &[&a, &b, &cc]);

    // apply → roll back → apply again gives the same state both ways
    c.rollback();
    assert_eq!(c.snapshot(&[&id], &[&a, &b, &cc]), before);
    c.try_block(vec![xfer(&bob, 3, &id, 1, &cc), xfer(&carol, 1, &id, 1, &a), burn(&bob, 4, &id, 2)]).unwrap();
    assert_eq!(c.snapshot(&[&id], &[&a, &b, &cc]), after);

    // ---- the cap counts issued serials: the burned #2 frees no room, numbers are never reused
    expect(c.try_block(vec![mint(&alice, 6, &id, &a, 3)]), "collection_cap_reached");
    c.try_block(vec![mint(&alice, 6, &id, &a, 2)]).unwrap();
    assert_eq!((c.counters(&id), c.holder(&id, 4), c.holder(&id, 5), c.holder(&id, 2)), ((5, 4), Some(a.clone()), Some(a.clone()), None));
    expect(c.try_block(vec![mint(&alice, 7, &id, &a, 1)]), "collection_cap_reached");

    // ---- ticker: cannot be resigned while items live; handing it over moves the mint right
    expect(c.try_block(vec![sobj_action(&alice, 7, sobj::ACTION_RESIGN, sobj::FEE_RESIGN, &id, json!({}))]), "collection_not_empty");
    // mint + burn + rollback in one block, then the whole collection is removed by rolling back its init
    let before = c.snapshot(&[&id], &[&a, &b, &cc]);
    c.try_block(vec![burn(&alice, 7, &id, 4), burn(&carol, 2, &id, 3)]).unwrap();
    assert_eq!(c.counters(&id), (5, 2));
    c.rollback();
    assert_eq!(c.snapshot(&[&id], &[&a, &b, &cc]), before);
    assert_eq!(c.storage.nft_item(&id, 3).unwrap().unwrap().uri.as_deref(), Some("ipfs://bafyOwnPointer"), "a rolled-back burn restores the item as it was");
}

#[test]
fn ticker_owner_change_moves_mint_right_and_resign_needs_empty_collection() {
    let ms = "\"sobjV2\": true, \"nft\"";
    let net = {
        let patch = "\"ship11\": true, \"aip36\": true, \"tokens\": true, \"nft\": { \"enabled\": true }".replace("\"nft\"", ms);
        let json = MAINNET_MILESTONES_JSON.replace("\"ship11\": true", &patch);
        Network::from_json(MAINNET_NETWORK_JSON, &json, MAINNET_EXCEPTIONS_JSON, MAINNET_GENESIS_GZ).unwrap()
    };
    let mut c = Chain::new(net);
    let (alice, bob) = (KeyPair::from_passphrase("alice").unwrap(), KeyPair::from_passphrase("bob").unwrap());
    let (a, b) = (alice.address(63).unwrap(), bob.address(63).unwrap());
    c.fund(&[&alice, &bob]);
    let reg = ticker(&alice, 1, "DOG", "https://dogs.example/meta");
    let id = reg.id.clone().unwrap();
    c.try_block(vec![reg]).unwrap();
    c.try_block(vec![nft_init(&alice, 2, &id, 10, 500)]).unwrap();
    c.storage.set_undo_enabled(true);
    // mint and hand the ticker over in the same block: the counters stay with the collection
    c.try_block(vec![mint(&alice, 3, &id, &a, 2), sobj_action(&alice, 4, sobj::ACTION_TRANSFER, sobj::FEE_TRANSFER, &id, json!({ "recipientId": b }))]).unwrap();
    assert_eq!((c.counters(&id), c.storage.token_owner(&id).unwrap()), ((2, 2), Some(b.clone())));
    expect(c.try_block(vec![mint(&alice, 5, &id, &a, 1)]), "not_collection_owner");
    c.try_block(vec![mint(&bob, 1, &id, &b, 1)]).unwrap();
    assert_eq!((c.counters(&id), c.holder(&id, 3)), ((3, 3), Some(b.clone())), "the new owner continues the numbering");
    // roll both blocks back and replay: same result
    let after = c.snapshot(&[&id], &[&a, &b]);
    c.rollback();
    c.rollback();
    assert_eq!((c.counters(&id), c.storage.token_owner(&id).unwrap()), ((0, 0), Some(a.clone())));
    c.try_block(vec![mint(&alice, 3, &id, &a, 2), sobj_action(&alice, 4, sobj::ACTION_TRANSFER, sobj::FEE_TRANSFER, &id, json!({ "recipientId": b }))]).unwrap();
    c.try_block(vec![mint(&bob, 1, &id, &b, 1)]).unwrap();
    assert_eq!(c.snapshot(&[&id], &[&a, &b]), after);
    // resign: refused with live items, allowed once everything is burned
    expect(c.try_block(vec![sobj_action(&bob, 2, sobj::ACTION_RESIGN, sobj::FEE_RESIGN, &id, json!({}))]), "collection_not_empty");
    c.try_block(vec![burn(&alice, 5, &id, 1), burn(&alice, 6, &id, 2), burn(&bob, 2, &id, 3)]).unwrap();
    assert_eq!(c.counters(&id), (3, 0));
    c.try_block(vec![sobj_action(&bob, 3, sobj::ACTION_RESIGN, sobj::FEE_RESIGN, &id, json!({}))]).unwrap();
    assert_eq!(c.storage.nft_audit().unwrap(), Vec::<String>::new());
}

#[test]
fn block_and_wallet_limits_and_forger_selection() {
    // small limits so the test stays fast: 5 items per block, 4 per wallet
    let net = network_nft(", \"maxMintPerBlock\": 5, \"maxPerWallet\": 4");
    let mut c = Chain::new(net.clone());
    let (alice, bob, carol) = (KeyPair::from_passphrase("alice").unwrap(), KeyPair::from_passphrase("bob").unwrap(), KeyPair::from_passphrase("carol").unwrap());
    let (a, b, cc) = (alice.address(63).unwrap(), bob.address(63).unwrap(), carol.address(63).unwrap());
    c.fund(&[&alice, &bob, &carol]);
    c.try_block(vec![]).unwrap();
    let (r1, r2) = (ticker(&alice, 1, "ONE", "https://one.example"), ticker(&bob, 1, "TWO", "https://two.example"));
    let (id1, id2) = (r1.id.clone().unwrap(), r2.id.clone().unwrap());
    c.try_block(vec![r1, r2]).unwrap();
    c.try_block(vec![nft_init(&alice, 2, &id1, 100, 0), nft_init(&bob, 2, &id2, 100, 0)]).unwrap();

    // consensus: a block with more than maxMintPerBlock items is invalid, whatever the collections
    expect(c.try_block(vec![mint(&alice, 3, &id1, &a, 3), mint(&bob, 3, &id2, &b, 3)]), "block_mint_limit");
    c.try_block(vec![mint(&alice, 3, &id1, &a, 3), mint(&bob, 3, &id2, &b, 2)]).unwrap();

    // wallet limit: alice holds 3 of 4
    expect(c.try_block(vec![mint(&alice, 4, &id1, &a, 2)]), "wallet_nft_limit");
    expect(c.try_block(vec![mint(&bob, 4, &id2, &a, 2)]), "wallet_nft_limit");
    c.try_block(vec![mint(&alice, 4, &id1, &a, 1)]).unwrap();
    expect(c.try_block(vec![xfer(&bob, 4, &id2, 1, &a)]), "wallet_nft_limit");
    // a transfer out makes room again
    c.try_block(vec![xfer(&alice, 5, &id1, 1, &cc), xfer(&bob, 4, &id2, 1, &a)]).unwrap();
    assert_eq!((c.held(&a), c.held(&b), c.held(&cc)), (4, 1, 1));

    // forger: the mint that does not fit the block limit is skipped and left for the next block
    let pool = vec![mint(&bob, 5, &id2, &b, 3), mint(&alice, 6, &id1, &cc, 3), mint(&carol, 1, &id1, &cc, 1)];
    let chosen = select_transactions(&c.storage, &net, pool.clone(), c.tip.height + 1).unwrap();
    let minted: u32 = chosen.iter().filter_map(|t| t.nft_asset()).map(|x| x.count.unwrap_or(0) as u32).sum();
    assert!(minted <= 5 && chosen.len() == 2, "{} transactions, {minted} items", chosen.len());
    assert!(chosen.iter().any(|t| t.id == pool[0].id), "the highest fee goes first");
    assert!(chosen.iter().any(|t| t.id == pool[2].id), "a smaller mint behind the skipped one still gets in");
    assert_eq!(c.storage.nft_audit().unwrap(), Vec::<String>::new());
}

#[tokio::test]
async fn mempool_rules() {
    let net = network_nft(", \"poolMaxPending\": 6");
    let mut c = Chain::new(net);
    let (alice, bob) = (KeyPair::from_passphrase("alice").unwrap(), KeyPair::from_passphrase("bob").unwrap());
    let (a, b) = (alice.address(63).unwrap(), bob.address(63).unwrap());
    c.fund(&[&alice, &bob]);
    c.try_block(vec![]).unwrap();
    let reg = ticker(&alice, 1, "POOL", "https://pool.example");
    let id = reg.id.clone().unwrap();
    c.try_block(vec![reg]).unwrap();
    c.try_block(vec![nft_init(&alice, 2, &id, 8, 0)]).unwrap();
    c.try_block(vec![mint(&alice, 3, &id, &b, 2)]).unwrap();
    let pool = Mempool::new(c.storage.clone(), vec![], 100);
    let code = |e: &std::collections::HashMap<String, sth_core::mempool::PoolError>, t: &Transaction| e.get(t.id.as_ref().unwrap()).map(|x| format!("{} {}", x.type_, x.message)).unwrap_or_default();

    // waiting mints count against the pool limit (6) and against the cap (8, 2 issued)
    let (m1, m2, m3) = (mint(&alice, 4, &id, &a, 4), mint(&alice, 5, &id, &a, 3), mint(&alice, 5, &id, &a, 2));
    let (r, e) = pool.add_many(vec![m1.clone()]).await;
    assert_eq!(r.accept.len(), 1, "{e:?}");
    let (_, e) = pool.add_many(vec![m2.clone()]).await;
    assert!(code(&e, &m2).starts_with("pool_mint_limit"), "{e:?}");
    let (r, e) = pool.add_many(vec![m3.clone()]).await;
    assert_eq!(r.accept.len(), 1, "{e:?}");
    let m4 = mint(&alice, 6, &id, &a, 1);
    let (_, e) = pool.add_many(vec![m4.clone()]).await;
    assert!(code(&e, &m4).starts_with("pool_mint_limit") || code(&e, &m4).starts_with("collection_cap_reached"), "{e:?}");

    // one pending transfer / burn per item
    let (t1, t2) = (xfer(&bob, 1, &id, 1, &a), burn(&bob, 2, &id, 1));
    let (r, e) = pool.add_many(vec![t1.clone()]).await;
    assert_eq!(r.accept.len(), 1, "{e:?}");
    let (_, e) = pool.add_many(vec![t2.clone()]).await;
    assert!(code(&e, &t2).starts_with("ERR_PENDING"), "{e:?}");
    // codes of the rules reach the client
    let t3 = xfer(&alice, 6, &id, 2, &a);
    let (_, e) = pool.add_many(vec![t3.clone()]).await;
    assert!(code(&e, &t3).starts_with("not_nft_holder"), "{e:?}");
    let t4 = mint_uri(&alice, 6, &id, &a, 1, "javascript:alert(1)");
    let (_, e) = pool.add_many(vec![t4.clone()]).await;
    assert!(code(&e, &t4).starts_with("nft_uri_invalid"), "{e:?}");

    // a ticker that is being handed over (or is on sale) cannot mint through the pool: the block could become invalid
    let pool = Mempool::new(c.storage.clone(), vec![], 100);
    let hand_over = sobj_action(&alice, 4, sobj::ACTION_TRANSFER, sobj::FEE_TRANSFER, &id, json!({ "recipientId": b }));
    let (r, e) = pool.add_many(vec![hand_over]).await;
    assert_eq!(r.accept.len(), 1, "{e:?}");
    let late = mint(&alice, 5, &id, &a, 1);
    let (_, e) = pool.add_many(vec![late.clone()]).await;
    assert!(code(&e, &late).starts_with("ERR_PENDING"), "{e:?}");
    c.try_block(vec![sobj_action(&alice, 4, sobj::ACTION_SELL, sobj::FEE_SELL, &id, json!({ "price": "100000000" }))]).unwrap();
    let pool = Mempool::new(c.storage.clone(), vec![], 100);
    let (_, e) = pool.add_many(vec![late.clone()]).await;
    assert!(code(&e, &late).starts_with("ERR_PENDING"), "{e:?}");
}

#[tokio::test]
async fn resync_from_scratch_matches_and_rest_api() {
    let net = network_nft("");
    let mut c = Chain::new(net.clone());
    let (alice, bob) = (KeyPair::from_passphrase("alice").unwrap(), KeyPair::from_passphrase("bob").unwrap());
    let (a, b) = (alice.address(63).unwrap(), bob.address(63).unwrap());
    c.fund(&[&alice, &bob]);
    c.try_block(vec![]).unwrap();
    let (r1, r2) = (ticker(&alice, 1, "CAT", "https://cats.example/meta/"), ticker(&alice, 2, "RAW", "QmNotAPointer"));
    let (id, raw) = (r1.id.clone().unwrap(), r2.id.clone().unwrap());
    c.try_block(vec![r1, r2]).unwrap();
    c.try_block(vec![nft_init(&alice, 3, &id, 300, 500), nft_init(&alice, 4, &raw, 10, 0)]).unwrap();
    c.try_block(vec![mint(&alice, 5, &id, &a, 50), mint(&alice, 6, &id, &b, 50)]).unwrap();
    c.try_block(vec![mint(&alice, 7, &id, &a, 50), mint_uri(&alice, 8, &raw, &b, 1, "ntfry://raw/1"), mint(&alice, 9, &raw, &b, 1)]).unwrap();
    c.try_block(vec![xfer(&alice, 10, &id, 1, &b), burn(&bob, 1, &id, 51), xfer(&bob, 2, &id, 52, &a), burn(&alice, 11, &id, 150)]).unwrap();
    let state = c.snapshot(&[&id, &raw], &[&a, &b]);
    assert_eq!(c.counters(&id), (150, 148));

    // a second node imports the same blocks in one bulk batch (no undo records) and ends in the same state
    let other = Chain::new(net);
    other.fund(&[&alice, &bob]);
    apply_blocks(&other.storage, &other.network, &c.blocks, ChainTip { height: 1, id: other.tip.id.clone() }, true).unwrap();
    assert_eq!(other.snapshot(&[&id, &raw], &[&a, &b]), state);

    // ---- REST
    let mempool = Arc::new(Mempool::new(c.storage.clone(), vec![], 100));
    let app = Arc::new(AppState::new(c.storage.clone(), mempool, vec![]));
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
    let (s, v) = get("/api/nft/CAT".into()).await;
    let d = &v["data"];
    assert_eq!(s, 200, "{v}");
    assert_eq!((d["id"].as_str(), d["symbol"].as_str(), d["owner"].as_str(), d["royaltyRecipient"].as_str()), (Some(id.as_str()), Some("CAT"), Some(a.as_str()), Some(a.as_str())));
    assert_eq!((d["cap"].as_u64(), d["lastSerial"].as_u64(), d["liveCount"].as_u64(), d["burned"].as_u64(), d["royaltyBps"].as_u64()), (Some(300), Some(150), Some(148), Some(2), Some(500)));
    assert_eq!(get(format!("/api/nft/{id}")).await.1["data"]["symbol"], "CAT");

    for path in ["/api/nft/CAT-1".to_string(), "/api/nft/cat/1".to_string(), format!("/api/nft/{id}/1")] {
        let (s, v) = get(path).await;
        let d = &v["data"];
        assert_eq!(s, 200, "{v}");
        assert_eq!((d["nft"].as_str(), d["holder"].as_str(), d["serial"].as_u64(), d["mintHeight"].as_u64(), d["uri"].as_str()), (Some("CAT-1"), Some(b.as_str()), Some(1), Some(5), Some("https://cats.example/meta/1")));
    }
    assert_eq!(get("/api/nft/CAT-51".into()).await.0, 404, "burned");
    assert_eq!(get("/api/nft/CAT-151".into()).await.0, 404, "never minted");
    assert_eq!(get("/api/nft/NOPE".into()).await.0, 404);
    assert_eq!(get("/api/nft/CAT-01".into()).await.0, 400);
    assert_eq!(get("/api/nft/CAT/0".into()).await.0, 400);
    assert_eq!(get("/api/nft/CAT--1".into()).await.0, 400);
    assert_eq!(get("/api/nft/CAT-1x".into()).await.0, 400);
    // own pointer wins; a collection base that is not a valid pointer gives an empty address
    assert_eq!(get("/api/nft/RAW-1".into()).await.1["data"]["uri"], "ntfry://raw/1");
    assert_eq!(get("/api/nft/RAW-2".into()).await.1["data"]["uri"], "");
    assert_eq!(get("/api/nft/RAW".into()).await.1["data"]["baseUri"], Value::Null);

    let (_, v) = get("/api/nft/CAT/items?limit=100&page=2".into()).await;
    assert_eq!((v["meta"]["totalCount"].as_u64(), v["data"].as_array().unwrap().len()), (Some(148), 48));
    let (_, v) = get("/api/nft/CAT/items?limit=3".into()).await;
    let serials: Vec<u64> = v["data"].as_array().unwrap().iter().map(|i| i["serial"].as_u64().unwrap()).collect();
    assert_eq!(serials, vec![1, 2, 3]);

    let (_, v) = get(format!("/api/wallets/{b}/nfts?limit=100")).await;
    assert_eq!((v["meta"]["totalCount"].as_u64(), v["data"].as_array().unwrap().len()), (Some(51), 51));
    assert!(v["data"].as_array().unwrap().iter().any(|i| i["nft"] == "RAW-1") && v["data"].as_array().unwrap().iter().all(|i| i["holder"] == b.as_str()));
    let (_, v) = get(format!("/api/wallets/{a}/nfts?limit=10&page=10")).await;
    assert_eq!((v["meta"]["totalCount"].as_u64(), v["data"].as_array().unwrap().len()), (Some(99), 9));

    let (_, v) = get("/api/tokens/CAT".into()).await;
    assert_eq!((v["data"]["nft"].as_bool(), v["data"]["supply"].as_str()), (Some(true), Some("0")));
    let (_, v) = get("/api/node/configuration".into()).await;
    let n = &v["data"]["constants"]["nft"];
    assert_eq!((n["enabled"].as_bool(), n["fees"]["mint"].as_str(), n["fees"]["transfer"].as_str(), n["fees"]["burn"].as_str(), n["fees"]["init"].as_str()), (Some(true), Some("1000000000"), Some("10000000"), Some("10000000"), Some("500000000000")));
    assert_eq!((n["limits"]["maxSupply"].as_u64(), n["limits"]["maxMintPerTx"].as_u64(), n["limits"]["maxMintPerBlock"].as_u64(), n["limits"]["maxPerWallet"].as_u64()), (Some(10_000), Some(50), Some(100), Some(10_000)));
    let (_, v) = get("/api/transactions/types".into()).await;
    assert_eq!(v["data"]["4"]["NftMint"], 0);
}

#[test]
fn legacy_second_signature_and_pq_v3_work_like_other_transactions() {
    use sth_core::crypto::pq::{self, PqKeyPair};
    use sth_core::crypto::transaction_pq_message;
    use sth_core::models::PqSignatureBlock;
    let mut list: Vec<Value> = serde_json::from_str(MAINNET_MILESTONES_JSON).unwrap();
    for (k, v) in [("aip36", json!(true)), ("tokens", json!(true)), ("sobjV2", json!(true)), ("nft", json!({ "enabled": true })), ("pq", json!({ "active": true, "feePerByte": 10_000 }))] {
        list[0][k] = v;
    }
    let net = Network::from_json(MAINNET_NETWORK_JSON, &serde_json::to_string(&list).unwrap(), MAINNET_EXCEPTIONS_JSON, MAINNET_GENESIS_GZ).unwrap();
    let mut c = Chain::new(net);
    let (alice, alice2, bob) = (KeyPair::from_passphrase("alice").unwrap(), KeyPair::from_passphrase("alice second").unwrap(), KeyPair::from_passphrase("bob").unwrap());
    let bob_pq = PqKeyPair::from_passphrase("bob pq");
    let (a, b) = (alice.address(63).unwrap(), bob.address(63).unwrap());
    c.fund(&[&alice, &bob]);
    let (r1, r2) = (ticker(&alice, 1, "LEG", "https://leg.example"), ticker(&bob, 1, "PQC", "https://pq.example"));
    let (id1, id2) = (r1.id.clone().unwrap(), r2.id.clone().unwrap());
    c.try_block(vec![r1, r2]).unwrap();
    c.try_block(vec![nft_init(&alice, 2, &id1, 100, 0), nft_init(&bob, 2, &id2, 100, 0)]).unwrap();

    // legacy second signature: required on every NFT transaction of the wallet, no surcharge
    c.try_block(vec![sign(tx(&alice, 3, json!({ "type": 1, "fee": "500000000", "asset": { "signature": { "publicKey": alice2.public_key_hex() } } })), &alice)]).unwrap();
    expect(c.try_block(vec![mint(&alice, 4, &id1, &a, 2)]), "MissingSecondSignatureError");
    let body = |n: u64| nft_tx(&alice, n, nft::MINT, MINT_FEE * 2, json!({ "id": id1, "count": 2, "recipientId": a }));
    expect(c.try_block(vec![sign2(body(4), &alice, Some(&bob))]), "InvalidSecondSignatureError");
    c.try_block(vec![sign2(body(4), &alice, Some(&alice2))]).unwrap();
    expect(c.try_block(vec![xfer(&alice, 5, &id1, 1, &b)]), "MissingSecondSignatureError");
    c.try_block(vec![sign2(nft_tx(&alice, 5, nft::TRANSFER, SMALL_FEE, json!({ "id": id1, "serial": 1, "recipientId": b })), &alice, Some(&alice2))]).unwrap();
    assert_eq!((c.counters(&id1), c.holder(&id1, 1)), ((2, 2), Some(b.clone())));

    // PQ-locked wallet: v3 with one ML-DSA-44 block, fee = NFT fee + surcharge of the block
    let surcharge = 10_000 * (3 + pq::SIG_LEN as u64);
    let sign_pq = |mut t: Transaction, key: &PqKeyPair| {
        let h = transaction_signing_hash(&t).unwrap();
        t.signature = Some(sign_schnorr_legacy(&h, bob.private_key()).unwrap());
        let m2 = transaction_pq_message(&t).unwrap();
        t.second_signatures = Some(vec![PqSignatureBlock { algorithm: 1, signature: hex::encode(key.sign(&m2).unwrap()) }]);
        t.id = Some(transaction_id(&t).unwrap());
        t
    };
    let v3 = |n: u64, type_: u16, fee: u64, asset: Value| {
        let mut t = nft_tx(&bob, n, type_, fee, asset);
        t.version = 3;
        t
    };
    let mut reg = tx(&bob, 3, json!({ "type": 1, "fee": (500_000_000 + surcharge).to_string(), "asset": { "signature": { "algorithm": 1, "publicKey": bob_pq.public_key_hex() } } }));
    reg.version = 3;
    c.try_block(vec![sign_pq(reg, &bob_pq)]).unwrap();
    expect(c.try_block(vec![mint(&bob, 4, &id2, &b, 50)]), "ERR_PQ_SECOND_SIGNATURE_REQUIRED");
    let asset = json!({ "id": id2, "count": 50, "recipientId": b });
    expect(c.try_block(vec![sign_pq(v3(4, nft::MINT, MINT_FEE * 50, asset.clone()), &bob_pq)]), "StaticFeeMismatchError");
    let pq_mint = sign_pq(v3(4, nft::MINT, MINT_FEE * 50 + surcharge, asset), &bob_pq);
    assert_eq!(wire(&pq_mint).len(), 179 + 3 + pq::SIG_LEN, "measured v3 mint: 2602 bytes");
    assert_eq!(wire(&pq_mint).len(), 2602);
    c.try_block(vec![pq_mint]).unwrap();
    c.try_block(vec![sign_pq(v3(5, nft::BURN, SMALL_FEE + surcharge, json!({ "id": id2, "serial": 50 })), &bob_pq), sign_pq(v3(6, nft::TRANSFER, SMALL_FEE + surcharge, json!({ "id": id2, "serial": 1, "recipientId": a })), &bob_pq)]).unwrap();
    assert_eq!((c.counters(&id2), c.holder(&id2, 1), c.holder(&id2, 50)), ((50, 49), Some(a.clone()), None));
    assert_eq!(c.storage.nft_audit().unwrap(), Vec::<String>::new());
}

/// Load scenario from the SHIP-26 risk table: a creator mints the full collection (10 000 items = 200 packs of 50,
/// two packs per block at the 100-items-per-block limit) to their own address.
#[test]
fn full_collection_to_the_creators_wallet() {
    let mut c = Chain::new(network_nft(""));
    let (alice, bob) = (KeyPair::from_passphrase("alice").unwrap(), KeyPair::from_passphrase("bob").unwrap());
    let (a, b) = (alice.address(63).unwrap(), bob.address(63).unwrap());
    c.fund(&[&alice, &bob]);
    c.try_block(vec![]).unwrap();
    let reg = ticker(&alice, 1, "FULL", "https://full.example/meta");
    let id = reg.id.clone().unwrap();
    c.try_block(vec![reg]).unwrap();
    c.try_block(vec![nft_init(&alice, 2, &id, 10_000, 500)]).unwrap();
    let started = std::time::Instant::now();
    let mut nonce = 3;
    let mut bytes = 0usize;
    for _ in 0..100 {
        let pair = vec![mint(&alice, nonce, &id, &a, 50), mint(&alice, nonce + 1, &id, &a, 50)];
        bytes += pair.iter().map(|t| wire(t).len()).sum::<usize>();
        // a third pack does not fit the block
        if nonce == 3 {
            expect(c.try_block(vec![pair[0].clone(), pair[1].clone(), mint(&alice, nonce + 2, &id, &a, 1)]), "block_mint_limit");
        }
        c.try_block(pair).unwrap();
        nonce += 2;
    }
    println!("10 000 items: 200 transactions, {bytes} bytes on chain, {:?}", started.elapsed());
    assert_eq!(bytes, 200 * 179, "≈ 36 KB for the whole collection");
    assert_eq!((c.counters(&id), c.held(&a)), ((10_000, 10_000), 10_000));
    assert_eq!((c.holder(&id, 1), c.holder(&id, 10_000), c.holder(&id, 10_001)), (Some(a.clone()), Some(a.clone()), None));
    expect(c.try_block(vec![mint(&alice, nonce, &id, &b, 1)]), "collection_cap_reached");
    // the wallet is full: nothing more can come in until something leaves
    let other = ticker(&bob, 1, "MORE", "https://more.example");
    let other_id = other.id.clone().unwrap();
    c.try_block(vec![other]).unwrap();
    c.try_block(vec![nft_init(&bob, 2, &other_id, 10, 0)]).unwrap();
    expect(c.try_block(vec![mint(&bob, 3, &other_id, &a, 1)]), "wallet_nft_limit");
    c.storage.set_undo_enabled(true);
    c.try_block(vec![burn(&alice, nonce, &id, 10_000), mint(&bob, 3, &other_id, &a, 1)]).unwrap();
    assert_eq!((c.counters(&id), c.held(&a)), ((10_000, 9_999), 10_000));
    c.rollback();
    assert_eq!((c.counters(&id), c.held(&a), c.holder(&other_id, 1)), ((10_000, 10_000), 10_000, None));
    assert_eq!(c.storage.nft_audit().unwrap(), Vec::<String>::new());
}

#[derive(clap::Parser)]
struct Cli {
    #[command(flatten)]
    tx: sth_core::cli::TxArgs,
}

/// The `tx nft-*` commands against a node's REST API: sign, post, forge the pool into a block, check the chain.
#[tokio::test]
async fn cli_end_to_end() {
    use clap::Parser;
    let net = network_nft("");
    let mut c = Chain::new(net.clone());
    let (alice, bob) = (KeyPair::from_passphrase("alice").unwrap(), KeyPair::from_passphrase("bob").unwrap());
    let (a, b) = (alice.address(63).unwrap(), bob.address(63).unwrap());
    c.fund(&[&alice, &bob]);
    c.try_block(vec![]).unwrap();
    let mempool = Arc::new(Mempool::new(c.storage.clone(), vec![], 100));
    let app = Arc::new(AppState::new(c.storage.clone(), mempool.clone(), vec![]));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { serve_listener(app, listener).await.unwrap() });
    let run = |who: &'static str, args: Vec<String>| {
        let base = base.clone();
        async move {
            let mut argv = vec!["tx".to_string(), "--passphrase".into(), who.into()];
            argv.extend(args);
            let cli = Cli::try_parse_from(argv).map_err(|e| e.to_string())?;
            sth_core::cli::run(sth_core::cli::ChainSource::Api(base), cli.tx).await.map_err(|e| format!("{e:#}"))
        }
    };
    let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    // forge everything that waits in the pool
    async fn forge(c: &mut Chain, net: &Network, pool: &Mempool) -> usize {
        let txs = select_transactions(&c.storage, net, pool.all().await, c.tip.height + 1).unwrap();
        let n = txs.len();
        c.try_block(txs).unwrap();
        pool.prune_confirmed().await;
        n
    }

    run("alice", s(&["obj-register", "--name", "CAT", "--data", "https://cats.example/meta"])).await.unwrap();
    assert_eq!(forge(&mut c, &net, &mempool).await, 1);
    // refused before anything is sent
    let e = run("alice", s(&["nft-init", "--ticker", "MY-CATS", "--cap", "10"])).await.unwrap_err();
    assert!(e.contains("nft_ticker_invalid"), "{e}");
    let e = run("alice", s(&["nft-init", "--ticker", "CAT", "--cap", "10", "--royalty-bps", "501"])).await.unwrap_err();
    assert!(e.contains("nft_init_invalid"), "{e}");
    let e = run("alice", s(&["nft-mint", "--collection", "CAT", "--to", &b, "--count", "1"])).await.unwrap_err();
    assert!(e.contains("nft_not_found"), "{e}");
    // flags may follow the subcommand; --dry-run posts nothing
    run("alice", s(&["nft-init", "--ticker", "cat", "--cap", "10", "--royalty-bps", "250", "--dry-run"])).await.unwrap();
    assert_eq!(mempool.len().await, 0);
    // royalty in percent: at most 5, two decimals, not together with basis points
    for bad in [vec!["--royalty-percent", "5.01"], vec!["--royalty-percent", "2.555"], vec!["--royalty-percent", "x"], vec!["--royalty-percent", "2.5", "--royalty-bps", "250"]] {
        let mut args = vec!["nft-init", "--ticker", "cat", "--cap", "10"];
        args.extend(bad.iter());
        assert!(run("alice", s(&args)).await.is_err(), "{bad:?}");
    }
    assert_eq!(mempool.len().await, 0);
    run("alice", s(&["nft-init", "--ticker", "cat", "--cap", "10", "--royalty-percent", "2.5"])).await.unwrap();
    assert_eq!(forge(&mut c, &net, &mempool).await, 1);
    let id = c.storage.token_id_by_symbol("CAT").unwrap().unwrap();
    let col = c.storage.nft_collection(&id).unwrap().unwrap();
    assert_eq!((col.cap, col.royalty_bps), (10, 250));

    let e = run("alice", s(&["nft-mint", "--collection", "CAT", "--to", &b, "--count", "2", "--uri", "https://x.io/1"])).await.unwrap_err();
    assert!(e.contains("nft_uri_invalid"), "{e}");
    run("alice", s(&["nft-mint", "--collection", "CAT", "--to", &b, "--count", "3"])).await.unwrap();
    run("alice", s(&["nft-mint", "--collection", "cat", "--to", &a, "--uri", "ipfs://bafyOwn", "--nonce", "4"])).await.unwrap();
    assert_eq!(forge(&mut c, &net, &mempool).await, 2);
    assert_eq!((c.counters(&id), c.holder(&id, 3), c.holder(&id, 4)), ((4, 4), Some(b.clone()), Some(a.clone())));
    assert_eq!(c.storage.nft_item(&id, 4).unwrap().unwrap().uri.as_deref(), Some("ipfs://bafyOwn"));

    let e = run("bob", s(&["nft-transfer", "--nft", "CAT-9", "--to", &a])).await.unwrap_err();
    assert!(e.contains("nft_not_found"), "{e}");
    let e = run("bob", s(&["nft-burn", "--nft", "CAT"])).await.unwrap_err();
    assert!(e.contains("nft_id_invalid"), "{e}");
    let e = run("alice", s(&["nft-burn", "--nft", "CAT-1"])).await.unwrap_err();
    assert!(e.contains("not_nft_holder"), "the node's answer reaches the user: {e}");
    run("bob", s(&["nft-transfer", "--nft", "CAT-1", "--to", &a, "--memo", "gift"])).await.unwrap();
    run("bob", s(&["nft-burn", "--nft", "cat-2", "--nonce", "2"])).await.unwrap();
    assert_eq!(forge(&mut c, &net, &mempool).await, 2);
    assert_eq!((c.counters(&id), c.holder(&id, 1), c.holder(&id, 2), c.held(&a), c.held(&b)), ((4, 3), Some(a.clone()), None, 2, 1));

    // the showcase of a collection is the token manifest: `token-meta` works for an NFT ticker, owner only
    let e = run("bob", s(&["token-meta", "--ticker", "CAT", "--name", "Fake"])).await.unwrap_err();
    assert!(e.contains("TokenNotOwnerError"), "{e}");
    run("alice", s(&["token-meta", "--ticker", "CAT", "--name", "Cats", "--description", "Ten cats", "--website", "https://cats.example"])).await.unwrap();
    assert_eq!(forge(&mut c, &net, &mempool).await, 1);
    let meta = c.storage.token_state(&id).unwrap().unwrap().meta.unwrap();
    assert_eq!((meta.name.as_str(), meta.description.as_deref(), meta.website.as_deref()), ("Cats", Some("Ten cats"), Some("https://cats.example")));
    assert_eq!(c.storage.nft_audit().unwrap(), Vec::<String>::new());
}

/// `pq.extraFee` through the CLI: after `pq-register` every transaction of the wallet goes v3 with
/// max(normal, 5 STH) + surcharge — a transfer (minimum), a ticker register and an NFT init (exact fees) are accepted.
#[tokio::test]
async fn cli_pq_wallet_pays_the_extra_fee() {
    use clap::Parser;
    let net = network_nft(" }, \"pq\": { \"active\": true, \"feePerByte\": 10000, \"commitmentGrace\": 3, \"extraFee\": 500000000");
    let mut c = Chain::new(net.clone());
    let (alice, bob) = (KeyPair::from_passphrase("alice").unwrap(), KeyPair::from_passphrase("bob").unwrap());
    c.fund(&[&alice, &bob]);
    c.try_block(vec![]).unwrap();
    c.try_block(vec![]).unwrap();
    let mempool = Arc::new(Mempool::new(c.storage.clone(), vec![], 100));
    let app = Arc::new(AppState::new(c.storage.clone(), mempool.clone(), vec![]));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { serve_listener(app, listener).await.unwrap() });
    let run = |args: &[&str]| {
        let mut argv = vec!["tx".to_string(), "--passphrase".into(), "bob".into(), "--second-passphrase".into(), "bob pq".into()];
        argv.extend(args.iter().map(|x| x.to_string()));
        let base = base.clone();
        async move { sth_core::cli::run(sth_core::cli::ChainSource::Api(base), Cli::try_parse_from(argv).unwrap().tx).await.map_err(|e| format!("{e:#}")) }
    };
    let pending_fees = |pool: Vec<Transaction>| pool.iter().map(|t| (t.type_group, t.type_, t.fee)).collect::<Vec<_>>();
    async fn forge(c: &mut Chain, net: &Network, pool: &Mempool) -> usize {
        let txs = select_transactions(&c.storage, net, pool.all().await, c.tip.height + 1).unwrap();
        let n = txs.len();
        c.try_block(txs).unwrap();
        pool.prune_confirmed().await;
        n
    }
    const S: u64 = 24_230_000;
    run(&["pq-register"]).await.unwrap();
    assert_eq!(pending_fees(mempool.all().await), vec![(1, 1, 500_000_000 + S)]);
    assert_eq!(forge(&mut c, &net, &mempool).await, 1);
    run(&["transfer", "--to", &alice.address(63).unwrap(), "--amount", "1"]).await.unwrap();
    run(&["obj-register", "--name", "DOG", "--data", "https://dogs.example/meta", "--nonce", "3"]).await.unwrap();
    assert_eq!(pending_fees(mempool.all().await).iter().map(|f| f.2).collect::<Vec<_>>(), vec![500_000_000 + S, 5_000_000_000 + S]);
    assert_eq!(forge(&mut c, &net, &mempool).await, 2);
    run(&["nft-init", "--ticker", "DOG", "--cap", "5"]).await.unwrap();
    assert_eq!(pending_fees(mempool.all().await), vec![(3, 0, 500_000_000_000 + S)]);
    assert_eq!(forge(&mut c, &net, &mempool).await, 1);
}
