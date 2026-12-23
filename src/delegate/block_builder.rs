//! Author: TechnoL0g
//!
//! Block assembly: pick mempool transactions (highest fee first, nonce order per sender, milestone
//! limits), compute totals / payload hash, sign the header with the delegate key.

use crate::config::Network;
use crate::crypto::{block_id, block_payload_hash, block_signing_hash, serialize_transaction, sign_ecdsa, KeyPair, SerializeOptions};
use crate::error::Result;
use crate::models::{Block, Transaction};
use crate::storage::Storage;

/// Choose and order transactions for the next block.
pub fn select_transactions(storage: &Storage, network: &Network, pool: Vec<Transaction>, height: u64) -> Result<Vec<Transaction>> {
    let m = network.milestone(height);
    let max_txs = m.max_transactions() as usize;
    let max_payload = m.max_payload() as usize;
    let mut txs = pool;
    // highest fee first; ties keep the older (lower nonce) first
    txs.sort_by(|a, b| b.fee.cmp(&a.fee).then(a.nonce.cmp(&b.nonce)));
    let mut chosen: Vec<Transaction> = Vec::new();
    let mut payload = 0usize;
    let mut minted = 0u32;
    let mut next_nonce: std::collections::HashMap<String, u64> = Default::default();
    // a sender's transactions must be included in nonce order without gaps
    let mut deferred: Vec<Transaction> = Vec::new();
    let mut progress = true;
    let mut candidates = txs;
    while progress && chosen.len() < max_txs {
        progress = false;
        for tx in candidates.drain(..) {
            if chosen.len() >= max_txs {
                break;
            }
            let expected = match next_nonce.get(&tx.sender_public_key) {
                Some(n) => *n,
                None => {
                    let addr = crate::crypto::address_from_public_key(&tx.sender_public_key, network.pubkey_hash)?;
                    storage.get_wallet(&addr)?.map(|w| w.nonce).unwrap_or(0) + 1
                }
            };
            let nonce = tx.nonce.unwrap_or(0);
            if nonce != expected {
                if nonce > expected {
                    deferred.push(tx);
                }
                continue;
            }
            let size = serialize_transaction(&tx, SerializeOptions::default(), network)?.len();
            if payload + size > max_payload {
                continue;
            }
            // SHIP-26: a mint that does not fit the block's item limit is skipped and stays in the pool
            let mint = if tx.type_ == crate::models::nft::MINT { tx.nft_asset().and_then(|a| a.count).unwrap_or(0) as u32 } else { 0 };
            if minted + mint > m.nft.max_mint_per_block {
                continue;
            }
            minted += mint;
            payload += size;
            next_nonce.insert(tx.sender_public_key.clone(), nonce + 1);
            chosen.push(tx);
            progress = true;
        }
        candidates = std::mem::take(&mut deferred);
        if candidates.is_empty() {
            break;
        }
    }
    Ok(chosen)
}

/// Most named offenders dropped one by one before the remaining selection is given up for an empty block.
const MAX_FORGE_RETRIES: usize = 16;

/// Forge the next block from `pool` and apply it to `storage`, without losing the slot to a bad transaction.
///
/// The pool only checks a transaction against the chain state, so one can be valid there and still be invalid at its
/// place in the block (the ticker it mints changed hands two transactions earlier, …). When the block is refused:
/// - the transactions the error names are left out and the block is rebuilt;
/// - an error that names none (or too many rebuilds) falls back to an empty block; only if that one is accepted the
///   whole selection is reported, so a failure that has nothing to do with the transactions drops nothing.
///
/// Returns the applied block and `(id, reason)` of every transaction the caller must remove from its pool.
pub fn forge_and_apply(
    storage: &Storage,
    network: &Network,
    keys: &KeyPair,
    pq: Option<&crate::crypto::pq::PqKeyPair>,
    previous: &Block,
    timestamp: u32,
    mut pool: Vec<Transaction>,
) -> Result<(Block, Vec<(String, String)>)> {
    use crate::error::Error;
    let height = previous.height + 1;
    let mut dropped: Vec<(String, String)> = Vec::new();
    for attempt in 0.. {
        let txs = select_transactions(storage, network, pool.clone(), height)?;
        let block = forge_block_with(network, keys, pq, previous, timestamp, txs)?;
        let tip = crate::sync::ChainTip { height: previous.height, id: previous.id.clone() };
        let err = match crate::sync::apply_blocks(storage, network, std::slice::from_ref(&block), tip, true) {
            Ok(_) => return Ok((block, dropped)),
            Err(e) => e,
        };
        // not about the content: the slot is in the future, or the chain moved under us
        if block.transactions.is_empty() || matches!(err, Error::FutureBlock(_)) || storage.get_last_height()? != previous.height {
            return Err(err);
        }
        let reason = err.to_string();
        let ids: Vec<String> = block.transactions.iter().filter_map(|t| t.id.clone()).collect();
        let named: Vec<String> = if matches!(err, Error::BlockValidation(_)) { ids.iter().filter(|id| reason.contains(id.as_str())).cloned().collect() } else { Vec::new() };
        if !named.is_empty() && attempt < MAX_FORGE_RETRIES {
            tracing::warn!("Block {height} was refused, rebuilding without {} transaction(s): {reason}", named.len());
            pool.retain(|t| t.id.as_ref().is_none_or(|id| !named.contains(id)));
            dropped.extend(named.into_iter().map(|id| (id, reason.clone())));
            continue;
        }
        tracing::error!("Block {height} with {} transactions was refused and no single transaction can be blamed — forging an empty block instead: {reason}", ids.len());
        let empty = forge_block_with(network, keys, pq, previous, timestamp, Vec::new())?;
        let tip = crate::sync::ChainTip { height: previous.height, id: previous.id.clone() };
        return match crate::sync::apply_blocks(storage, network, std::slice::from_ref(&empty), tip, true) {
            Ok(_) => {
                dropped.extend(ids.into_iter().map(|id| (id, reason.clone())));
                Ok((empty, dropped))
            }
            // an empty block fails too: the transactions were not the cause, keep them
            Err(_) => Err(err),
        };
    }
    unreachable!("the loop returns")
}

/// Build and sign the block at `height` on top of `previous` for `slot_timestamp` (version-0, classic signature).
pub fn forge_block(network: &Network, keys: &KeyPair, previous: &Block, timestamp: u32, txs: Vec<Transaction>) -> Result<Block> {
    forge_block_with(network, keys, None, previous, timestamp, txs)
}

/// Like [`forge_block`]; with a PQ key under milestone `pq.blocks` the block is version 1 and carries the hybrid
/// `pqSignature` over `sha256(header || blockSignature)`.
pub fn forge_block_with(network: &Network, keys: &KeyPair, pq: Option<&crate::crypto::pq::PqKeyPair>, previous: &Block, timestamp: u32, txs: Vec<Transaction>) -> Result<Block> {
    let height = previous.height + 1;
    let m = network.milestone(height);
    let hybrid = m.pq.blocks && pq.is_some();
    let mut payload_length = 0u32;
    let mut total_amount = 0u64;
    let mut total_fee = 0u64;
    for tx in &txs {
        payload_length += serialize_transaction(tx, SerializeOptions::default(), network)?.len() as u32;
        total_amount += tx.amount;
        total_fee += tx.fee;
    }
    let mut block = Block {
        id: None,
        version: if hybrid { crate::models::BLOCK_VERSION_PQ } else { m.block_version() },
        timestamp,
        previous_block: previous.id.clone().unwrap_or_default(),
        height,
        number_of_transactions: txs.len() as u32,
        total_amount,
        total_fee,
        reward: m.reward,
        payload_length,
        payload_hash: String::new(),
        generator_public_key: keys.public_key_hex(),
        block_signature: None,
        pq_signature: None,
        transactions: txs,
    };
    for (i, tx) in block.transactions.iter_mut().enumerate() {
        tx.block_height = Some(height);
        tx.sequence = Some(i as u32);
    }
    block.payload_hash = block_payload_hash(&block)?;
    let hash = block_signing_hash(&block)?;
    block.block_signature = Some(sign_ecdsa(&hash, keys.private_key())?);
    if let Some(pq) = pq.filter(|_| hybrid) {
        let m_b = crate::crypto::block_pq_message(&block)?;
        block.pq_signature = Some(crate::models::PqSignatureBlock { algorithm: crate::crypto::pq::ALG_ML_DSA_44, signature: hex::encode(pq.sign_with_ctx(&m_b, crate::crypto::pq::BLOCK_CTX)?) });
    }
    block.id = Some(block_id(&block)?);
    for tx in block.transactions.iter_mut() {
        tx.block_id = block.id.clone();
    }
    Ok(block)
}
