//! Author: TechnoL0g
//! `/api/nft*` — SHIP-26 native NFT (typeGroup 4). Item ids are `TICKER-SERIAL` (`CAT-1`); pointers are returned as
//! plain strings and must be escaped by the client before display.

use super::{not_found, page_params, paginate, ApiResult, Params, Shared};
use crate::storage::{NftCollection, NftItem, TokenState};
use axum::extract::{Path, Query, State};
use axum::Json;
use serde_json::{json, Value};

fn collection(st: &Shared, key: &str) -> Result<(String, TokenState, NftCollection), super::ApiError> {
    let (id, t) = super::tokens::resolve(st, key).map_err(|_| not_found("NFT collection"))?;
    let c = st.storage.nft_collection(&id)?.ok_or_else(|| not_found("NFT collection"))?;
    Ok((id, t, c))
}

/// Metadata base of a collection = the pointer stored in its ticker sObject.
fn base_uri(st: &Shared, id: &str) -> Option<String> {
    st.storage.get_sobject(id).ok().flatten().and_then(|(_, rec)| rec.data.ntfry_data)
}

fn collection_json(st: &Shared, id: &str, t: &TokenState, c: &NftCollection) -> Value {
    let base = base_uri(st, id);
    json!({
        "id": id, "symbol": t.symbol, "nft": true,
        "owner": t.owner,
        "cap": c.cap, "lastSerial": c.last_serial, "liveCount": c.live_count, "burned": c.last_serial - c.live_count,
        "listed": c.listed,
        "royaltyBps": c.royalty_bps,
        "royaltyRecipient": t.owner,
        "initHeight": c.init_height,
        "baseUri": base.as_deref().filter(|b| crate::nft::uri_ok(b)),
        "meta": super::tokens::meta_json(id, t),
    })
}

fn item_json(id: &str, symbol: &str, base: Option<&str>, serial: u32, item: &NftItem) -> Value {
    json!({
        "nft": format!("{symbol}-{serial}"),
        "collectionId": id, "symbol": symbol, "serial": serial,
        "holder": item.holder,
        "mintHeight": item.minted,
        "uri": crate::nft::item_uri(item.uri.as_deref(), base, serial),
        "ownUri": item.uri.is_some(),
        "listed": item.price.is_some(),
        "price": item.price.map(|p| p.to_string()),
    })
}

fn item_response(st: &Shared, key: &str, serial: u32) -> ApiResult {
    let (id, t, _) = collection(st, key)?;
    let item = st.storage.nft_item(&id, serial)?.ok_or_else(|| not_found("NFT"))?;
    Ok(Json(json!({ "data": item_json(&id, &t.symbol, base_uri(st, &id).as_deref(), serial, &item) })))
}

/// `GET /api/nft/CAT` (ticker or collection id) → collection; `GET /api/nft/CAT-1` → item.
pub async fn by_key(State(st): State<Shared>, Path(key): Path<String>) -> ApiResult {
    if key.contains('-') {
        let (ticker, serial) = crate::nft::parse_nft_id(&key).ok_or_else(|| super::ApiError(axum::http::StatusCode::BAD_REQUEST, "nft_id_invalid: expected TICKER-SERIAL, e.g. CAT-1".into()))?;
        if ticker.contains('-') {
            return Err(super::ApiError(axum::http::StatusCode::BAD_REQUEST, "nft_id_invalid: a collection ticker has no hyphen, expected TICKER-SERIAL".into()));
        }
        return item_response(&st, ticker, serial);
    }
    let (id, t, c) = collection(&st, &key)?;
    Ok(Json(json!({ "data": collection_json(&st, &id, &t, &c) })))
}

/// `GET /api/nft/:collection/:serial`.
pub async fn item(State(st): State<Shared>, Path((key, serial)): Path<(String, String)>) -> ApiResult {
    item_response(&st, &key, parse_serial(&serial)?)
}

/// `GET /api/nft/:collection/items` — live items in serial order.
pub async fn items(State(st): State<Shared>, Path(key): Path<String>, Query(q): Query<Params>) -> ApiResult {
    let (id, t, c) = collection(&st, &key)?;
    let (page, limit) = page_params(&q);
    let base = base_uri(&st, &id);
    let data: Vec<Value> = st.storage.nft_items(&id, (page - 1) * limit, limit)?.iter().map(|(serial, item)| item_json(&id, &t.symbol, base.as_deref(), *serial, item)).collect();
    Ok(Json(paginate(&format!("/nft/{key}/items"), &q, c.live_count as usize, data)))
}

fn parse_serial(serial: &str) -> Result<u32, super::ApiError> {
    crate::nft::parse_nft_id(&format!("X-{serial}")).map(|(_, s)| s).ok_or_else(|| super::ApiError(axum::http::StatusCode::BAD_REQUEST, "nft_id_invalid: serial must be a number >= 1 without leading zeros".into()))
}

fn history_response(st: &Shared, key: &str, serial: u32, path: String, q: &Params) -> ApiResult {
    let (id, t, c) = collection(st, key)?;
    if serial > c.last_serial {
        return Err(not_found("NFT"));
    }
    let (page, limit) = page_params(q);
    let (total, events) = st.storage.nft_history(&id, serial, (page - 1) * limit, limit, q.ascending())?;
    let data: Vec<Value> = events
        .iter()
        .map(|e| {
            let mut v = json!({ "event": e.event, "nft": format!("{}-{serial}", t.symbol), "txId": e.tx_id, "height": e.height, "timestamp": super::render::timestamp_json(&st.network, e.timestamp), "from": e.from, "to": e.to });
            if let Some(p) = e.price {
                v["price"] = json!(p.to_string());
                if let Some(r) = e.royalty {
                    v["royalty"] = json!(r.to_string());
                    v["royaltyRecipient"] = json!(e.royalty_recipient);
                    v["sellerReceives"] = json!((p - r).to_string());
                }
            }
            v
        })
        .collect();
    Ok(Json(paginate(&path, q, total, data)))
}

/// `GET /api/nft/:collection/:serial/history` — every mint / transfer / sell / buy / cancel / burn of the item,
/// newest first (`?orderBy=height:asc` for the chronological order); works for burned items too.
pub async fn history(State(st): State<Shared>, Path((key, serial)): Path<(String, String)>, Query(q): Query<Params>) -> ApiResult {
    history_response(&st, &key, parse_serial(&serial)?, format!("/nft/{key}/{serial}/history"), &q)
}

/// `GET /api/nft/CAT-1/history`.
pub async fn history_by_key(State(st): State<Shared>, Path(key): Path<String>, Query(q): Query<Params>) -> ApiResult {
    let (ticker, serial) = crate::nft::parse_nft_id(&key).filter(|(t, _)| !t.contains('-')).ok_or_else(|| super::ApiError(axum::http::StatusCode::BAD_REQUEST, "nft_id_invalid: expected TICKER-SERIAL, e.g. CAT-1".into()))?;
    history_response(&st, ticker, serial, format!("/nft/{key}/history"), &q)
}

/// A listing: the item plus what a purchase pays out (royalty goes to the ticker owner at the time of the sale).
fn order_json(id: &str, t: &TokenState, c: &NftCollection, base: Option<&str>, serial: u32, item: &NftItem) -> Value {
    let price = item.price.unwrap_or(0);
    let royalty = crate::nft::royalty(price, c.royalty_bps, &item.holder, Some(&t.owner));
    let mut v = item_json(id, &t.symbol, base, serial, item);
    v["seller"] = json!(item.holder);
    v["royalty"] = json!(royalty.to_string());
    v["royaltyRecipient"] = json!(t.owner);
    v["sellerReceives"] = json!((price - royalty).to_string());
    v
}

/// `GET /api/nft/:collection/orders` — items listed for sale, in serial order.
pub async fn orders(State(st): State<Shared>, Path(key): Path<String>, Query(q): Query<Params>) -> ApiResult {
    let (id, t, c) = collection(&st, &key)?;
    let (page, limit) = page_params(&q);
    let base = base_uri(&st, &id);
    let data: Vec<Value> = st.storage.nft_orders(&id, (page - 1) * limit, limit)?.iter().map(|(serial, item)| order_json(&id, &t, &c, base.as_deref(), *serial, item)).collect();
    Ok(Json(paginate(&format!("/nft/{key}/orders"), &q, c.listed as usize, data)))
}

/// `GET /api/wallets/:address/nft-orders` — items the wallet has listed for sale.
pub async fn wallet_orders(State(st): State<Shared>, Path(address): Path<String>, Query(q): Query<Params>) -> ApiResult {
    let (page, limit) = page_params(&q);
    let (total, list) = st.storage.nft_seller_orders(&address, (page - 1) * limit, limit)?;
    let mut data = Vec::new();
    for (id, serial) in list {
        let (Some(t), Some(c), Some(item)) = (st.storage.token_state(&id)?, st.storage.nft_collection(&id)?, st.storage.nft_item(&id, serial)?) else { continue };
        data.push(order_json(&id, &t, &c, base_uri(&st, &id).as_deref(), serial, &item));
    }
    Ok(Json(paginate(&format!("/wallets/{address}/nft-orders"), &q, total, data)))
}

/// `GET /api/wallets/:address/nfts`.
pub async fn wallet_nfts(State(st): State<Shared>, Path(address): Path<String>, Query(q): Query<Params>) -> ApiResult {
    let (page, limit) = page_params(&q);
    let total = st.storage.nft_wallet_count(&address)? as usize;
    let mut known: std::collections::HashMap<String, (String, Option<String>)> = Default::default();
    let mut data = Vec::new();
    for (id, serial) in st.storage.nft_wallet_items(&address, (page - 1) * limit, limit)? {
        if !known.contains_key(&id) {
            let symbol = st.storage.token_state(&id)?.map(|t| t.symbol).unwrap_or_default();
            known.insert(id.clone(), (symbol, base_uri(&st, &id)));
        }
        let (symbol, base) = &known[&id];
        if let Some(item) = st.storage.nft_item(&id, serial)? {
            data.push(item_json(&id, symbol, base.as_deref(), serial, &item));
        }
    }
    Ok(Json(paginate(&format!("/wallets/{address}/nfts"), &q, total, data)))
}
