//! Author: TechnoL0g
//!
//! SHIP-26 native NFT rules (typeGroup 4). A collection is a ticker token initialized with `token::FLAG_NFT`;
//! items are numbered by the chain (`CAT-1`, `CAT-2`, …). Errors start with the stable code of the SHIP-26 table.

use crate::config::Milestone;
use crate::models::{nft, NftAsset, Transaction};
use crate::storage::{NftCollection, NftItem};

/// Metadata pointer rule: 1..=255 printable ASCII bytes without spaces, scheme `https://`, `ipfs://` or `ntfry://`.
/// The node never opens the pointer; escaping on display is the client's job.
pub fn uri_ok(s: &str) -> bool {
    (1..=nft::MAX_URI).contains(&s.len())
        && s.bytes().all(|b| (0x21..=0x7e).contains(&b))
        && nft::URI_SCHEMES.iter().any(|p| s.len() > p.len() && s.starts_with(p))
}

/// `CAT-1` → (`CAT`, 1): split at the last hyphen, serial = digits only, no leading zero, ≥ 1.
pub fn parse_nft_id(s: &str) -> Option<(&str, u32)> {
    let (ticker, serial) = s.rsplit_once('-')?;
    if ticker.is_empty() || serial.is_empty() || serial.starts_with('0') || !serial.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((ticker, serial.parse().ok()?))
}

/// Metadata address of an item: its own pointer, else `<collection base>/<serial>`; empty when the base fails [`uri_ok`].
pub fn item_uri(own: Option<&str>, base: Option<&str>, serial: u32) -> String {
    if let Some(u) = own {
        return u.to_string();
    }
    match base.filter(|b| uri_ok(b)) {
        Some(b) => format!("{}/{serial}", b.trim_end_matches('/')),
        None => String::new(),
    }
}

/// Royalty of a sale: `price × bps / 10 000`, rounded down; nothing when the seller is the collection owner.
pub fn royalty(price: u64, royalty_bps: u16, seller: &str, collection_owner: Option<&str>) -> u64 {
    if collection_owner.is_none() || collection_owner == Some(seller) {
        return 0;
    }
    (price as u128 * royalty_bps as u128 / 10_000) as u64
}

/// Stateless checks: activation, exact fee (+ PQ surcharge), field ranges. Returns the parsed asset.
pub fn check_nft_format(tx: &Transaction, ms: &Milestone) -> Result<NftAsset, String> {
    if !ms.nft.enabled {
        return Err("nft_not_active: NFT transactions need milestone nft.enabled (SHIP-26)".into());
    }
    let a = tx.nft_asset().ok_or("nft_id_invalid: missing or malformed asset.nft")?;
    if tx.amount != 0 || tx.vendor_field.as_deref().is_some_and(|v| !v.is_empty()) {
        return Err("nft_id_invalid: amount must be 0 and vendorField empty (use memo)".into());
    }
    if a.id.len() != 64 || !a.id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err("nft_id_invalid: collection id must be 32 bytes of lowercase hex".into());
    }
    let recipient_ok = |a: &NftAsset| a.recipient_id.as_deref().is_some_and(|r| crate::crypto::address_to_bytes(r).is_ok());
    let fee = match tx.type_ {
        nft::MINT => {
            let count = a.count.unwrap_or(0);
            if count == 0 || count > ms.nft.max_mint_per_tx {
                return Err(format!("mint_count_invalid: count must be 1..={}", ms.nft.max_mint_per_tx));
            }
            if a.serial.is_some() || a.memo.is_some() || a.price.is_some() || !recipient_ok(&a) {
                return Err("nft_id_invalid: mint carries count, recipientId and an optional uri".into());
            }
            if let Some(u) = &a.uri {
                if count != 1 || !uri_ok(u) {
                    return Err("nft_uri_invalid: own uri needs count = 1, 1..=255 printable ASCII, scheme https:// | ipfs:// | ntfry://".into());
                }
            }
            ms.nft.mint_fee.saturating_mul(count as u64)
        }
        nft::TRANSFER => {
            if a.serial.unwrap_or(0) == 0 || a.count.is_some() || a.uri.is_some() || a.price.is_some() || !recipient_ok(&a) {
                return Err("nft_id_invalid: transfer carries serial >= 1, recipientId and an optional memo".into());
            }
            if a.memo.as_deref().is_some_and(|m| m.is_empty() || m.len() > nft::MAX_MEMO || m.chars().any(char::is_control)) {
                return Err("nft_id_invalid: memo must be 1..=64 bytes without control characters".into());
            }
            ms.nft.transfer_fee
        }
        nft::SELL | nft::BUY | nft::CANCEL => {
            if !ms.nft.market {
                return Err("nft_not_active: the NFT market needs milestone nft.market (SHIP-26)".into());
            }
            if a.serial.unwrap_or(0) == 0 || a.count.is_some() || a.uri.is_some() || a.memo.is_some() || a.recipient_id.is_some() {
                return Err("nft_id_invalid: a market transaction carries serial >= 1 and (sell / buy) a price".into());
            }
            if tx.type_ == nft::CANCEL {
                if a.price.is_some() {
                    return Err("nft_id_invalid: cancel carries only serial >= 1".into());
                }
                ms.nft.cancel_fee
            } else {
                if !a.price.is_some_and(|p| (1..=nft::MAX_PRICE).contains(&p)) {
                    return Err(format!("nft_price_invalid: price must be 1..={} smartoshi", nft::MAX_PRICE));
                }
                if tx.type_ == nft::SELL { ms.nft.sell_fee } else { ms.nft.buy_fee }
            }
        }
        _ => {
            if a.serial.unwrap_or(0) == 0 || a.count.is_some() || a.uri.is_some() || a.memo.is_some() || a.recipient_id.is_some() || a.price.is_some() {
                return Err("nft_id_invalid: burn carries only serial >= 1".into());
            }
            ms.nft.burn_fee
        }
    };
    let fee = fee + tx.pq_surcharge(ms.pq.fee_per_byte);
    if tx.fee != fee {
        return Err(format!("StaticFeeMismatchError: NFT fee must be exactly {fee} (milestone nft), transaction pays {}", tx.fee));
    }
    Ok(a)
}

/// NFT state needed by the stateful rules (storage + pending changes of the batch / pool).
pub trait NftView {
    fn collection(&self, id: &str) -> Option<NftCollection>;
    /// Current owner of the collection = owner of its ticker.
    fn collection_owner(&self, id: &str) -> Option<String>;
    /// Live (not burned) item.
    fn item(&self, id: &str, serial: u32) -> Option<NftItem>;
    fn wallet_count(&self, address: &str) -> u32;
}

/// Wallet-aware rules. `sender` is the transaction sender address.
pub fn check_nft(tx: &Transaction, a: &NftAsset, sender: &str, view: &dyn NftView, ms: &Milestone) -> Result<(), String> {
    let c = view.collection(&a.id).ok_or("nft_not_found: no such collection")?;
    let room = |address: &str, add: u32| -> Result<(), String> {
        if view.wallet_count(address).saturating_add(add) > ms.nft.max_per_wallet {
            return Err(format!("wallet_nft_limit: {address} would hold more than {} NFT", ms.nft.max_per_wallet));
        }
        Ok(())
    };
    match tx.type_ {
        nft::MINT => {
            if view.collection_owner(&a.id).as_deref() != Some(sender) {
                return Err("not_collection_owner: only the owner of the ticker can mint".into());
            }
            let count = a.count.unwrap_or(0) as u32;
            if c.last_serial.saturating_add(count) > c.cap {
                return Err(format!("collection_cap_reached: {} of {} serials issued", c.last_serial, c.cap));
            }
            room(a.recipient_id.as_deref().unwrap_or_default(), count)
        }
        _ => {
            let serial = a.serial.unwrap_or(0);
            let item = view.item(&a.id, serial).ok_or("nft_not_found: no such item (never minted or burned)")?;
            if tx.type_ == nft::BUY {
                let listed = item.price.ok_or("nft_not_listed: the item is not for sale")?;
                if a.price != Some(listed) {
                    return Err(format!("nft_price_mismatch: the item is listed for {listed} smartoshi"));
                }
                if item.holder == sender {
                    return Err("nft_self_buy: the seller cannot buy the own item (cancel the listing instead)".into());
                }
                return room(sender, 1);
            }
            if item.holder != sender {
                return Err("not_nft_holder: only the current holder can transfer, burn, list or withdraw".into());
            }
            match (tx.type_, item.price) {
                (nft::CANCEL, None) => return Err("nft_not_listed: the item is not for sale".into()),
                (nft::CANCEL, Some(_)) => return Ok(()),
                (_, Some(_)) => return Err("nft_listed: the item is listed for sale — cancel the listing first".into()),
                _ => {}
            }
            match (tx.type_, a.recipient_id.as_deref()) {
                (nft::TRANSFER, Some(to)) if to != sender => room(to, 1),
                _ => Ok(()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nft_id_parser() {
        assert_eq!(parse_nft_id("CAT-1"), Some(("CAT", 1)));
        assert_eq!(parse_nft_id("A-B-42"), Some(("A-B", 42)));
        for bad in ["CAT", "CAT-", "-1", "CAT-0", "CAT-01", "CAT-1a", "CAT-+1", "CAT-99999999999"] {
            assert_eq!(parse_nft_id(bad), None, "{bad}");
        }
    }

    #[test]
    fn uri_rules() {
        for ok in ["https://x.io/a.json", "ipfs://bafybeigdyr", "ntfry://topic/1"] {
            assert!(uri_ok(ok), "{ok}");
        }
        let long = format!("https://{}", "a".repeat(248));
        assert!(!uri_ok(&long) && uri_ok(&long[..255]));
        for bad in ["", "https://", "http://x.io", "javascript:alert(1)", "data:text/html,x", "https://x.io/a b", "https://x.io/\n", "https://x.io/é", "HTTPS://x.io"] {
            assert!(!uri_ok(bad), "{bad}");
        }
        assert_eq!(item_uri(None, Some("https://x.io/meta/"), 7), "https://x.io/meta/7");
        assert_eq!(item_uri(None, Some("QmV1a2b3"), 7), "");
        assert_eq!(item_uri(Some("ipfs://own"), Some("https://x.io"), 7), "ipfs://own");
    }
}
