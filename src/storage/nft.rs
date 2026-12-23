//! Author: TechnoL0g
//!
//! SHIP-26 NFT state. Kept outside the wallet records so a wallet with thousands of items stays small:
//!   `nfc:<collectionId>`                       → [`NftCollection`] (counters, cap, royalty)
//!   `nf:<collectionId>:<serial BE u32>`        → [`NftItem`] (live items only)
//!   `nfw:<address>:<collectionId>:<serial BE>` → empty (items of a wallet)
//!   `nfn:<address>`                            → u32 BE (items held by the wallet)
//!   `nfo:<collectionId>:<serial BE>`           → empty (items listed for sale, per collection)
//!   `nfs:<address>:<collectionId>:<serial BE>` → empty (items listed for sale, per seller)
//!   `nfb:<height BE u64>:<collectionId>:<serial BE>:<tx index BE u32>` → the item as it was before a burn / buy /
//!     cancel, kept for `UNDO_DEPTH` blocks to roll the block back
//!   `nfh:<collectionId>:<serial BE>:<height BE u64><seq BE u32>` → [`NftEvent`] (history of an item, kept after a burn)
//!   `nfm:<mint tx id>`                         → u32 BE (first serial the mint received)
//! The last two are read-only indexes for the API (not consensus). A purchase also adds its seller and royalty
//! recipient to the wallet transaction index (`wt:`), so the incoming STH shows in their history.
//! Blocks are applied in transaction order and reverted in reverse order inside the block's sled transaction.

use super::*;
use crate::models::{nft, token};

const PREFIX_NFT_COLLECTION: &[u8] = b"nfc:";
const PREFIX_NFT_ITEM: &[u8] = b"nf:";
const PREFIX_NFT_WALLET: &[u8] = b"nfw:";
const PREFIX_NFT_COUNT: &[u8] = b"nfn:";
const PREFIX_NFT_BURNED: &[u8] = b"nfb:";
const PREFIX_NFT_ORDER: &[u8] = b"nfo:";
const PREFIX_NFT_SELLER: &[u8] = b"nfs:";
const PREFIX_NFT_HISTORY: &[u8] = b"nfh:";
const PREFIX_NFT_MINT: &[u8] = b"nfm:";

/// One step in the life of an item: `mint`, `transfer`, `sell`, `buy`, `cancel` or `burn`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NftEvent {
    pub event: String,
    pub tx_id: String,
    pub height: u64,
    pub timestamp: u32,
    /// Minter, previous holder, seller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// New holder (mint, transfer, buy).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// Asking price (sell) or price paid (buy), smartoshi.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<u64>,
    /// Buy: part of the price paid to the collection owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub royalty: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub royalty_recipient: Option<String>,
}

impl NftEvent {
    /// Seller and royalty recipient of a purchase, without the buyer (already indexed as the sender).
    pub fn sale_parties(&self, buyer: &str) -> Vec<String> {
        let mut out: Vec<String> = [&self.from, &self.royalty_recipient].into_iter().flatten().filter(|a| a.as_str() != buyer).cloned().collect();
        out.dedup();
        out
    }
}

/// tx id → (royalty, recipient) of the purchases of a batch, computed with the STH legs.
pub(super) type NftSales = HashMap<String, (u64, Option<String>)>;

fn history_prefix(id: &str, serial: u32) -> Vec<u8> {
    let mut k = prefixed(PREFIX_NFT_HISTORY, id);
    k.push(b':');
    k.extend_from_slice(&serial.to_be_bytes());
    k.push(b':');
    k
}

fn history_key(id: &str, serial: u32, height: u64, seq: u32) -> Vec<u8> {
    let mut k = history_prefix(id, serial);
    k.extend_from_slice(&height.to_be_bytes());
    k.extend_from_slice(&seq.to_be_bytes());
    k
}

/// Consensus state of a collection. Invariant: `live_count <= last_serial <= cap`; item records = `live_count`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NftCollection {
    /// Size cap, compared with `last_serial` (a burn frees no room).
    pub cap: u32,
    /// Royalty in basis points (0..=500), immutable; paid to the current ticker owner by the stage-2 market.
    pub royalty_bps: u16,
    /// Serials issued so far (the next item gets `last_serial + 1`; numbers are never reused).
    pub last_serial: u32,
    /// Items that exist now.
    pub live_count: u32,
    pub init_height: u64,
    /// Items listed for sale now.
    #[serde(default)]
    pub listed: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NftItem {
    pub holder: String,
    /// Height of the mint.
    pub minted: u64,
    /// Own metadata pointer (single-item mints only); absent = collection base + serial.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    /// Asking price in smartoshi while the item is listed for sale (a listed item cannot be transferred or burned).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price: Option<u64>,
}

type TxResult<T> = std::result::Result<T, ConflictableTransactionError<Error>>;

fn item_key(id: &str, serial: u32) -> Vec<u8> {
    let mut k = prefixed(PREFIX_NFT_ITEM, id);
    k.push(b':');
    k.extend_from_slice(&serial.to_be_bytes());
    k
}

fn wallet_key(address: &str, id: &str, serial: u32) -> Vec<u8> {
    let mut k = prefixed(PREFIX_NFT_WALLET, address);
    k.push(b':');
    k.extend_from_slice(id.as_bytes());
    k.push(b':');
    k.extend_from_slice(&serial.to_be_bytes());
    k
}

fn burned_prefix(height: u64) -> Vec<u8> {
    let mut k = PREFIX_NFT_BURNED.to_vec();
    k.extend_from_slice(&height.to_be_bytes());
    k
}

fn burned_key(height: u64, id: &str, serial: u32, tx_index: usize) -> Vec<u8> {
    let mut k = burned_prefix(height);
    k.push(b':');
    k.extend_from_slice(id.as_bytes());
    k.push(b':');
    k.extend_from_slice(&serial.to_be_bytes());
    k.push(b':');
    k.extend_from_slice(&(tx_index as u32).to_be_bytes());
    k
}

fn order_key(id: &str, serial: u32) -> Vec<u8> {
    let mut k = prefixed(PREFIX_NFT_ORDER, id);
    k.push(b':');
    k.extend_from_slice(&serial.to_be_bytes());
    k
}

fn seller_key(address: &str, id: &str, serial: u32) -> Vec<u8> {
    let mut k = prefixed(PREFIX_NFT_SELLER, address);
    k.push(b':');
    k.extend_from_slice(id.as_bytes());
    k.push(b':');
    k.extend_from_slice(&serial.to_be_bytes());
    k
}

/// Put an item on / take it off the two listing indexes.
fn index_listing(t: &TransactionalTree, seller: &str, id: &str, serial: u32, on: bool) -> TxResult<()> {
    if on {
        t.insert(order_key(id, serial), &[][..])?;
        t.insert(seller_key(seller, id, serial), &[][..])?;
    } else {
        t.remove(order_key(id, serial))?;
        t.remove(seller_key(seller, id, serial))?;
    }
    Ok(())
}

/// The item as it was before transaction `tx_index` of the block (written by burn / buy / cancel).
fn take_undo(t: &TransactionalTree, height: u64, id: &str, serial: u32, tx_index: usize) -> TxResult<NftItem> {
    let key = burned_key(height, id, serial, tx_index);
    let item = match get_json(t, &key)? {
        Some(i) => i,
        None => return abort(Error::Sync(format!("no undo record for NFT {id}:{serial} at height {height}"))),
    };
    t.remove(key)?;
    Ok(item)
}

fn serial_of(key: &[u8]) -> u32 {
    let n = key.len();
    if n < 4 {
        return 0;
    }
    u32::from_be_bytes([key[n - 4], key[n - 3], key[n - 2], key[n - 1]])
}

fn get_json<T: serde::de::DeserializeOwned>(t: &TransactionalTree, key: &[u8]) -> TxResult<Option<T>> {
    match t.get(key)? {
        Some(v) => Ok(Some(serde_json::from_slice(&v).map_err(Error::Json).or_else(abort)?)),
        None => Ok(None),
    }
}

fn put_json<T: Serialize>(t: &TransactionalTree, key: Vec<u8>, v: &T) -> TxResult<()> {
    t.insert(key, serde_json::to_vec(v).map_err(Error::Json).or_else(abort)?)?;
    Ok(())
}

fn bump_count(t: &TransactionalTree, address: &str, delta: i64) -> TxResult<()> {
    let key = prefixed(PREFIX_NFT_COUNT, address);
    let cur = t.get(&key)?.map(|v| serial_of(&v)).unwrap_or(0) as i64;
    let next = cur + delta;
    if next < 0 {
        return abort(Error::Sync(format!("negative NFT count for {address}")));
    }
    if next == 0 {
        t.remove(key)?;
    } else {
        t.insert(key, (next as u32).to_be_bytes().as_slice())?;
    }
    Ok(())
}

fn collection_of(t: &TransactionalTree, id: &str) -> TxResult<NftCollection> {
    match get_json(t, &prefixed(PREFIX_NFT_COLLECTION, id))? {
        Some(c) => Ok(c),
        None => abort(Error::Sync(format!("nft_not_found: collection {id}"))),
    }
}

fn live_item(t: &TransactionalTree, id: &str, serial: u32) -> TxResult<NftItem> {
    match get_json(t, &item_key(id, serial))? {
        Some(i) => Ok(i),
        None => abort(Error::Sync(format!("nft_not_found: item {id}:{serial}"))),
    }
}

impl Storage {
    /// Apply the NFT effects of one (already validated) block, in transaction order.
    pub(super) fn nft_apply_block(t: &TransactionalTree, block: &Block, net: u8, keep_burned: bool, sales: &NftSales) -> TxResult<()> {
        for (tx_index, tx) in block.transactions.iter().enumerate() {
            if let Some(a) = tx.token_asset().filter(|a| tx.type_ == token::INIT && a.flags.unwrap_or(0) & token::FLAG_NFT != 0) {
                let c = NftCollection { cap: a.supply_cap.unwrap_or(0) as u32, royalty_bps: a.royalty_bps.unwrap_or(0), last_serial: 0, live_count: 0, init_height: block.height, listed: 0 };
                put_json(t, prefixed(PREFIX_NFT_COLLECTION, &a.id), &c)?;
                continue;
            }
            let Some(a) = tx.nft_asset() else { continue };
            let sender = address_from_public_key(&tx.sender_public_key, net).or_else(abort)?;
            let ckey = prefixed(PREFIX_NFT_COLLECTION, &a.id);
            let mut c = collection_of(t, &a.id)?;
            let seq = tx.sequence.unwrap_or(tx_index as u32);
            let tx_id = tx.id.clone().unwrap_or_default();
            let event = |event: &str, from: &str, to: Option<&str>, price: Option<u64>| NftEvent { event: event.into(), tx_id: tx_id.clone(), height: block.height, timestamp: block.timestamp, from: Some(from.to_string()), to: to.map(str::to_string), price, royalty: None, royalty_recipient: None };
            match tx.type_ {
                nft::MINT => {
                    let to = a.recipient_id.clone().unwrap_or_default();
                    let count = a.count.unwrap_or(0) as u32;
                    for serial in c.last_serial + 1..=c.last_serial + count {
                        put_json(t, item_key(&a.id, serial), &NftItem { holder: to.clone(), minted: block.height, uri: a.uri.clone(), price: None })?;
                        t.insert(wallet_key(&to, &a.id, serial), &[][..])?;
                        put_json(t, history_key(&a.id, serial, block.height, seq), &event("mint", &sender, Some(&to), None))?;
                    }
                    t.insert(prefixed(PREFIX_NFT_MINT, &tx_id), (c.last_serial + 1).to_be_bytes().as_slice())?;
                    c.last_serial += count;
                    c.live_count += count;
                    bump_count(t, &to, count as i64)?;
                    put_json(t, ckey, &c)?;
                }
                nft::TRANSFER => {
                    let serial = a.serial.unwrap_or(0);
                    let to = a.recipient_id.clone().unwrap_or_default();
                    let mut item = live_item(t, &a.id, serial)?;
                    put_json(t, history_key(&a.id, serial, block.height, seq), &event("transfer", &item.holder, Some(&to), None))?;
                    t.remove(wallet_key(&item.holder, &a.id, serial))?;
                    bump_count(t, &item.holder, -1)?;
                    item.holder = to.clone();
                    t.insert(wallet_key(&to, &a.id, serial), &[][..])?;
                    bump_count(t, &to, 1)?;
                    put_json(t, item_key(&a.id, serial), &item)?;
                }
                nft::SELL => {
                    let serial = a.serial.unwrap_or(0);
                    let mut item = live_item(t, &a.id, serial)?;
                    item.price = a.price;
                    put_json(t, history_key(&a.id, serial, block.height, seq), &event("sell", &item.holder, None, a.price))?;
                    index_listing(t, &item.holder, &a.id, serial, true)?;
                    put_json(t, item_key(&a.id, serial), &item)?;
                    c.listed += 1;
                    put_json(t, ckey, &c)?;
                }
                nft::BUY | nft::CANCEL => {
                    let serial = a.serial.unwrap_or(0);
                    let mut item = live_item(t, &a.id, serial)?;
                    if keep_burned {
                        put_json(t, burned_key(block.height, &a.id, serial, tx_index), &item)?;
                    }
                    index_listing(t, &item.holder, &a.id, serial, false)?;
                    if tx.type_ == nft::BUY {
                        let mut ev = event("buy", &item.holder, Some(&sender), item.price);
                        let (royalty, recipient) = sales.get(&tx_id).cloned().unwrap_or((0, None));
                        (ev.royalty, ev.royalty_recipient) = (Some(royalty), recipient);
                        for party in ev.sale_parties(&sender) {
                            t.insert(tx_order_key(PREFIX_WALLET_TX, &party, block.height, seq), tx_id.as_bytes())?;
                        }
                        put_json(t, history_key(&a.id, serial, block.height, seq), &ev)?;
                    } else {
                        put_json(t, history_key(&a.id, serial, block.height, seq), &event("cancel", &item.holder, None, None))?;
                    }
                    item.price = None;
                    if tx.type_ == nft::BUY {
                        t.remove(wallet_key(&item.holder, &a.id, serial))?;
                        bump_count(t, &item.holder, -1)?;
                        item.holder = sender.clone();
                        t.insert(wallet_key(&sender, &a.id, serial), &[][..])?;
                        bump_count(t, &sender, 1)?;
                    }
                    put_json(t, item_key(&a.id, serial), &item)?;
                    c.listed = c.listed.saturating_sub(1);
                    put_json(t, ckey, &c)?;
                }
                nft::BURN => {
                    let serial = a.serial.unwrap_or(0);
                    let item = live_item(t, &a.id, serial)?;
                    if keep_burned {
                        put_json(t, burned_key(block.height, &a.id, serial, tx_index), &item)?;
                    }
                    put_json(t, history_key(&a.id, serial, block.height, seq), &event("burn", &item.holder, None, None))?;
                    t.remove(item_key(&a.id, serial))?;
                    t.remove(wallet_key(&sender, &a.id, serial))?;
                    bump_count(t, &sender, -1)?;
                    c.live_count = c.live_count.saturating_sub(1);
                    put_json(t, ckey, &c)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Undo the NFT effects of one block, newest transaction first.
    pub(super) fn nft_revert_block(t: &TransactionalTree, block: &Block, net: u8) -> TxResult<()> {
        for (tx_index, tx) in block.transactions.iter().enumerate().rev() {
            if let Some(a) = tx.token_asset().filter(|a| tx.type_ == token::INIT && a.flags.unwrap_or(0) & token::FLAG_NFT != 0) {
                t.remove(prefixed(PREFIX_NFT_COLLECTION, &a.id))?;
                continue;
            }
            let Some(a) = tx.nft_asset() else { continue };
            let sender = address_from_public_key(&tx.sender_public_key, net).or_else(abort)?;
            let ckey = prefixed(PREFIX_NFT_COLLECTION, &a.id);
            let mut c = collection_of(t, &a.id)?;
            let seq = tx.sequence.unwrap_or(tx_index as u32);
            if tx.type_ != nft::MINT {
                let key = history_key(&a.id, a.serial.unwrap_or(0), block.height, seq);
                if let (true, Some(ev)) = (tx.type_ == nft::BUY, get_json::<NftEvent>(t, &key)?) {
                    for party in ev.sale_parties(&sender) {
                        t.remove(tx_order_key(PREFIX_WALLET_TX, &party, block.height, seq))?;
                    }
                }
                t.remove(key)?;
            }
            match tx.type_ {
                nft::MINT => {
                    let to = a.recipient_id.clone().unwrap_or_default();
                    let count = (a.count.unwrap_or(0) as u32).min(c.last_serial);
                    t.remove(prefixed(PREFIX_NFT_MINT, tx.id.as_deref().unwrap_or_default()))?;
                    for serial in c.last_serial - count + 1..=c.last_serial {
                        t.remove(history_key(&a.id, serial, block.height, seq))?;
                        t.remove(item_key(&a.id, serial))?;
                        t.remove(wallet_key(&to, &a.id, serial))?;
                    }
                    c.last_serial -= count;
                    c.live_count = c.live_count.saturating_sub(count);
                    bump_count(t, &to, -(count as i64))?;
                    put_json(t, ckey, &c)?;
                }
                nft::TRANSFER => {
                    let serial = a.serial.unwrap_or(0);
                    let mut item = live_item(t, &a.id, serial)?;
                    t.remove(wallet_key(&item.holder, &a.id, serial))?;
                    bump_count(t, &item.holder, -1)?;
                    item.holder = sender.clone();
                    t.insert(wallet_key(&sender, &a.id, serial), &[][..])?;
                    bump_count(t, &sender, 1)?;
                    put_json(t, item_key(&a.id, serial), &item)?;
                }
                nft::SELL => {
                    let serial = a.serial.unwrap_or(0);
                    let mut item = live_item(t, &a.id, serial)?;
                    index_listing(t, &item.holder, &a.id, serial, false)?;
                    item.price = None;
                    put_json(t, item_key(&a.id, serial), &item)?;
                    c.listed = c.listed.saturating_sub(1);
                    put_json(t, ckey, &c)?;
                }
                nft::BUY | nft::CANCEL => {
                    let serial = a.serial.unwrap_or(0);
                    let before = take_undo(t, block.height, &a.id, serial, tx_index)?;
                    if tx.type_ == nft::BUY {
                        t.remove(wallet_key(&sender, &a.id, serial))?;
                        bump_count(t, &sender, -1)?;
                        t.insert(wallet_key(&before.holder, &a.id, serial), &[][..])?;
                        bump_count(t, &before.holder, 1)?;
                    }
                    index_listing(t, &before.holder, &a.id, serial, true)?;
                    put_json(t, item_key(&a.id, serial), &before)?;
                    c.listed += 1;
                    put_json(t, ckey, &c)?;
                }
                nft::BURN => {
                    let serial = a.serial.unwrap_or(0);
                    let item = take_undo(t, block.height, &a.id, serial, tx_index)?;
                    t.insert(wallet_key(&sender, &a.id, serial), &[][..])?;
                    bump_count(t, &sender, 1)?;
                    put_json(t, item_key(&a.id, serial), &item)?;
                    c.live_count += 1;
                    put_json(t, ckey, &c)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Drop burn undo records below the undo window (garbage only, never consensus).
    pub(super) fn nft_prune_burned(&self, tip: u64) {
        if tip <= UNDO_DEPTH {
            return;
        }
        let stale: Vec<IVec> = self.tree.range(PREFIX_NFT_BURNED.to_vec()..burned_prefix(tip - UNDO_DEPTH + 1)).keys().filter_map(|k| k.ok()).collect();
        for k in stale {
            let _ = self.tree.remove(k);
        }
    }

    pub fn nft_collection(&self, id: &str) -> Result<Option<NftCollection>> {
        Ok(self.tree.get(prefixed(PREFIX_NFT_COLLECTION, id))?.map(|v| serde_json::from_slice(&v)).transpose()?)
    }

    /// Live item (burned and never-minted serials answer `None`).
    pub fn nft_item(&self, id: &str, serial: u32) -> Result<Option<NftItem>> {
        Ok(self.tree.get(item_key(id, serial))?.map(|v| serde_json::from_slice(&v)).transpose()?)
    }

    /// Items held by `address`.
    pub fn nft_wallet_count(&self, address: &str) -> Result<u32> {
        Ok(self.tree.get(prefixed(PREFIX_NFT_COUNT, address))?.map(|v| serial_of(&v)).unwrap_or(0))
    }

    /// Live items of a collection in serial order.
    pub fn nft_items(&self, id: &str, offset: usize, limit: usize) -> Result<Vec<(u32, NftItem)>> {
        let mut p = prefixed(PREFIX_NFT_ITEM, id);
        p.push(b':');
        let mut out = Vec::new();
        for item in self.tree.scan_prefix(p).skip(offset).take(limit) {
            let (k, v) = item?;
            out.push((serial_of(&k), serde_json::from_slice(&v)?));
        }
        Ok(out)
    }

    /// History of one item (burned items included): total and one page, newest first unless `ascending`.
    pub fn nft_history(&self, id: &str, serial: u32, offset: usize, limit: usize, ascending: bool) -> Result<(usize, Vec<NftEvent>)> {
        let p = history_prefix(id, serial);
        let total = self.tree.scan_prefix(&p).count();
        let values = self.tree.scan_prefix(&p).values();
        let page: Vec<IVec> = if ascending { values.skip(offset).take(limit).collect::<std::result::Result<_, _>>()? } else { values.rev().skip(offset).take(limit).collect::<std::result::Result<_, _>>()? };
        Ok((total, page.iter().map(|v| serde_json::from_slice(v)).collect::<std::result::Result<_, _>>()?))
    }

    /// The history record transaction `tx_id` left on an item at `height`.
    pub fn nft_event_of(&self, id: &str, serial: u32, height: u64, tx_id: &str) -> Result<Option<NftEvent>> {
        let mut p = history_prefix(id, serial);
        p.extend_from_slice(&height.to_be_bytes());
        for v in self.tree.scan_prefix(p).values() {
            let ev: NftEvent = serde_json::from_slice(&v?)?;
            if ev.tx_id == tx_id {
                return Ok(Some(ev));
            }
        }
        Ok(None)
    }

    /// First serial a confirmed mint received (the last one is `first + count - 1`).
    pub fn nft_mint_first_serial(&self, tx_id: &str) -> Result<Option<u32>> {
        Ok(self.tree.get(prefixed(PREFIX_NFT_MINT, tx_id))?.map(|v| serial_of(&v)))
    }

    /// Seller and royalty recipient of a confirmed purchase (known from state only); empty for anything else.
    pub fn nft_sale_parties(&self, tx: &Transaction, height: u64) -> Result<Vec<String>> {
        let Some(a) = tx.nft_asset().filter(|_| tx.type_ == nft::BUY) else { return Ok(Vec::new()) };
        let (Some(tx_id), Some(serial)) = (tx.id.as_deref(), a.serial) else { return Ok(Vec::new()) };
        let buyer = address_from_public_key(&tx.sender_public_key, self.network.pubkey_hash)?;
        Ok(self.nft_event_of(&a.id, serial, height, tx_id)?.map(|e| e.sale_parties(&buyer)).unwrap_or_default())
    }

    /// Every wallet a confirmed transaction touches: [`tx_addresses`] plus the parties of an NFT purchase.
    pub fn tx_parties(&self, tx: &Transaction, height: u64) -> Result<Vec<String>> {
        let mut out = tx_addresses(tx, self.network.pubkey_hash)?;
        out.extend(self.nft_sale_parties(tx, height)?);
        out.sort();
        out.dedup();
        Ok(out)
    }

    /// Items of a collection listed for sale, in serial order.
    pub fn nft_orders(&self, id: &str, offset: usize, limit: usize) -> Result<Vec<(u32, NftItem)>> {
        let mut p = prefixed(PREFIX_NFT_ORDER, id);
        p.push(b':');
        let mut out = Vec::new();
        for k in self.tree.scan_prefix(p).keys().skip(offset).take(limit) {
            let serial = serial_of(&k?);
            if let Some(item) = self.nft_item(id, serial)? {
                out.push((serial, item));
            }
        }
        Ok(out)
    }

    /// Items `address` has listed for sale: total and one page of (collectionId, serial).
    pub fn nft_seller_orders(&self, address: &str, offset: usize, limit: usize) -> Result<(usize, Vec<(String, u32)>)> {
        let mut p = prefixed(PREFIX_NFT_SELLER, address);
        p.push(b':');
        let total = self.tree.scan_prefix(&p).count();
        let mut out = Vec::new();
        for k in self.tree.scan_prefix(&p).keys().skip(offset).take(limit) {
            let k = k?;
            let id = String::from_utf8_lossy(k.get(p.len()..k.len().saturating_sub(5)).unwrap_or_default()).into_owned();
            out.push((id, serial_of(&k)));
        }
        Ok((total, out))
    }

    /// Items of a wallet as (collectionId, serial), ordered by collection then serial.
    pub fn nft_wallet_items(&self, address: &str, offset: usize, limit: usize) -> Result<Vec<(String, u32)>> {
        let mut p = prefixed(PREFIX_NFT_WALLET, address);
        p.push(b':');
        let mut out = Vec::new();
        for k in self.tree.scan_prefix(&p).keys().skip(offset).take(limit) {
            let k = k?;
            let id = String::from_utf8_lossy(k.get(p.len()..k.len().saturating_sub(5)).unwrap_or_default()).into_owned();
            out.push((id, serial_of(&k)));
        }
        Ok(out)
    }

    /// Full-scan consistency check (tests / `doctor`): every collection satisfies `live <= last <= cap`, has exactly
    /// `live_count` item records, and the wallet index + counters match the item records.
    pub fn nft_audit(&self) -> Result<Vec<String>> {
        let mut problems = Vec::new();
        let mut held: HashMap<String, u32> = HashMap::new();
        let mut total_listed = 0usize;
        for entry in self.tree.scan_prefix(PREFIX_NFT_COLLECTION) {
            let (k, v) = entry?;
            let id = String::from_utf8_lossy(&k[PREFIX_NFT_COLLECTION.len()..]).into_owned();
            let c: NftCollection = serde_json::from_slice(&v)?;
            if !(c.live_count <= c.last_serial && c.last_serial <= c.cap) {
                problems.push(format!("{id}: live {} / last {} / cap {}", c.live_count, c.last_serial, c.cap));
            }
            let items = self.nft_items(&id, 0, usize::MAX)?;
            if items.len() as u32 != c.live_count {
                problems.push(format!("{id}: {} item records, liveCount {}", items.len(), c.live_count));
            }
            let listed = items.iter().filter(|(_, i)| i.price.is_some()).count();
            let mut op = prefixed(PREFIX_NFT_ORDER, &id);
            op.push(b':');
            if listed as u32 != c.listed || self.tree.scan_prefix(op).count() != listed {
                problems.push(format!("{id}: {listed} listed items, counter {}, order index differs", c.listed));
            }
            for (serial, item) in items {
                if item.price.is_some() && self.tree.get(seller_key(&item.holder, &id, serial))?.is_none() {
                    problems.push(format!("{id}:{serial}: missing seller index for {}", item.holder));
                }
                total_listed += 1 - item.price.is_none() as usize;
                if serial == 0 || serial > c.last_serial {
                    problems.push(format!("{id}: serial {serial} outside 1..={}", c.last_serial));
                }
                if self.tree.get(wallet_key(&item.holder, &id, serial))?.is_none() {
                    problems.push(format!("{id}:{serial}: missing wallet index for {}", item.holder));
                }
                *held.entry(item.holder).or_default() += 1;
            }
        }
        if self.tree.scan_prefix(PREFIX_NFT_SELLER).count() != total_listed {
            problems.push(format!("seller index does not match the {total_listed} listed items"));
        }
        let indexed = self.tree.scan_prefix(PREFIX_NFT_WALLET).count();
        if indexed as u32 != held.values().sum::<u32>() {
            problems.push(format!("wallet index has {indexed} entries, items {}", held.values().sum::<u32>()));
        }
        for entry in self.tree.scan_prefix(PREFIX_NFT_COUNT) {
            let (k, v) = entry?;
            let address = String::from_utf8_lossy(&k[PREFIX_NFT_COUNT.len()..]).into_owned();
            if held.remove(&address).unwrap_or(0) != serial_of(&v) {
                problems.push(format!("{address}: counter {} does not match its items", serial_of(&v)));
            }
        }
        problems.extend(held.into_keys().map(|a| format!("{a}: holds items but has no counter")));
        Ok(problems)
    }
}
