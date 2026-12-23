//! Author: TechnoL0g
//!
//! Node / network resources: blockchain, node status, configuration (+crypto), fees, transaction
//! types & schemas, peers (legacy shape), `/api/node/peers` health dashboard, sObjects (empty).

use super::render::human_time;
use super::{last_height, not_found, paginate, slice_page, ApiResult, Params, Shared};
use crate::config::FEE_NAMES;
use crate::error::Error;
use axum::extract::{Path, Query, State};
use axum::Json;
use serde_json::{json, Map, Value};
use std::time::Instant;

const SCHEMAS_JSON: &str = include_str!("schemas.json");

/// Legacy root: `GET /` → `{ "data": "Hello World!" }` (netfory-provider health probe).
pub async fn hello() -> ApiResult {
    Ok(Json(json!({ "data": "Hello World!" })))
}

pub async fn blockchain(State(st): State<Shared>) -> ApiResult {
    let last = st.storage.get_last_block()?.ok_or_else(|| not_found("Block"))?;
    Ok(Json(json!({ "data": { "block": { "height": last.height, "id": last.id }, "supply": st.network.supply(last.height).to_string() } })))
}

pub async fn status(State(st): State<Shared>) -> ApiResult {
    let h = last_height(&st)?;
    let network_height = st.peer_table.as_ref().map(|t| t.best_height()).unwrap_or(h).max(h);
    Ok(Json(json!({ "data": {
        "synced": network_height.saturating_sub(h) <= 1,
        "now": h,
        "irohEndpointId": st.iroh.as_ref().map(|i| i.id().to_string()),
        "irohWalletApi": st.iroh.as_ref().map(|i| i.wallet_api.stats_json()),
        "blocksCount": network_height as i64 - h as i64,
        "timestamp": st.network.now_epoch(),
        "nodeType": st.storage.node_type(),
        "light": st.storage.light_status(),
    } })))
}

pub async fn syncing(State(st): State<Shared>) -> ApiResult {
    let last = st.storage.get_last_block()?;
    let h = last.as_ref().map(|b| b.height).unwrap_or(0);
    let network_height = st.peer_table.as_ref().map(|t| t.best_height()).unwrap_or(h).max(h);
    Ok(Json(json!({ "data": {
        "syncing": network_height.saturating_sub(h) > 1,
        "blocks": network_height as i64 - h as i64,
        "height": h,
        "id": last.and_then(|b| b.id),
    } })))
}

pub async fn configuration(State(st): State<Shared>) -> ApiResult {
    let h = last_height(&st)?;
    let m = st.network.milestone(h.max(1));
    let fees: Map<String, Value> = m.fees.static_fees.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
    let mut ports = Map::new();
    ports.insert("@smartholdem/core-api".into(), json!(4003));
    if st.peer_table.is_some() {
        ports.insert("@smartholdem/core-p2p".into(), json!(st.peer_table.as_ref().map(|t| t.port()).unwrap_or(4001)));
    }
    let df = st.mempool.dynamic_fees();
    let dynamic_fees = if df.enabled {
        json!({ "enabled": true, "minFeePool": df.min_fee_pool, "minFeeBroadcast": df.min_fee_broadcast, "addonBytes": df.addon_bytes_api() })
    } else {
        json!({ "enabled": false })
    };
    Ok(Json(json!({ "data": {
        "core": { "version": env!("CARGO_PKG_VERSION"), "implementation": "sth-core-pq" },
        "quantumShield": { "stage": if m.pq.blocks { "C" } else if m.pq.active { "B" } else { "A" }, "algorithms": [crate::crypto::pq::ALG_ML_DSA_44], "commitmentPrefix": crate::crypto::pq::COMMITMENT_PREFIX, "activation": st.network.pq_activation_height() },
        "pq": { "active": m.pq.active, "activation": st.network.pq_activation_height(), "algorithms": if m.pq.active { vec![crate::crypto::pq::ALG_ML_DSA_44] } else { vec![] }, "feePerByte": m.pq.fee_per_byte.to_string(), "extraFee": m.pq.extra_fee.map(|f| f.to_string()), "commitmentGrace": m.pq.commitment_grace, "publicKeyBytes": crate::crypto::pq::PK_LEN, "signatureBytes": crate::crypto::pq::SIG_LEN,
            "blocks": m.pq.blocks, "blocksActivation": st.network.pq_blocks_activation_height(), "blocksGrace": m.pq.blocks_grace, "blockVersion": if m.pq.blocks { crate::models::BLOCK_VERSION_PQ } else { m.block_version() } },
        "finality": { "hard": m.finality.active, "quorum": m.finality_quorum(), "activeDelegates": m.active_delegates, "finalizedHeight": st.storage.latest_finality_cert()?.map(|c| c.height).unwrap_or(0) },
        "nethash": st.network.nethash,
        "slip44": st.network.slip44,
        "wif": st.network.wif,
        "token": st.network.token,
        "symbol": st.network.symbol,
        "explorer": st.network.explorer,
        "version": st.network.pubkey_hash,
        "ports": Value::Object(ports),
        "constants": {
            "height": m.height, "reward": m.reward.to_string(), "activeDelegates": m.active_delegates, "blocktime": m.blocktime,
            "block": { "version": m.block_version(), "idFullSha256": m.id_full_sha256(), "maxTransactions": m.max_transactions(), "maxPayload": m.max_payload() },
            "epoch": human_time(st.network.epoch_unix),
            "tokens": m.tokens,
            "tokenMarket": token_market_json(m),
            "masternodes": masternodes_json(m),
            "nft": {
                "enabled": m.nft.enabled,
                "typeGroup": crate::models::TYPE_GROUP_NFT,
                "flag": crate::models::token::FLAG_NFT,
                "fees": { "init": m.token_fees.init.to_string(), "mint": m.nft.mint_fee.to_string(), "transfer": m.nft.transfer_fee.to_string(), "burn": m.nft.burn_fee.to_string(), "sell": m.nft.sell_fee.to_string(), "buy": m.nft.buy_fee.to_string(), "cancel": m.nft.cancel_fee.to_string() },
                "market": m.nft.market,
                "limits": { "maxSupply": m.nft.max_supply, "maxMintPerTx": m.nft.max_mint_per_tx, "maxMintPerBlock": m.nft.max_mint_per_block, "maxPerWallet": m.nft.max_per_wallet, "poolMaxPending": m.nft.pool_max_pending },
                "maxRoyaltyBps": crate::models::nft::MAX_ROYALTY_BPS,
                "uriSchemes": crate::models::nft::URI_SCHEMES,
            },
            "sobjFees": { "register": crate::models::sobj::FEE_REGISTER.to_string(), "tickerRegister": m.sobj_fees.ticker_register.to_string() },
            "tokenFees": { "init": m.token_fees.init.to_string(), "transfer": m.token_fees.transfer.to_string(), "transferPerRecipient": m.token_fees.transfer_per_recipient.to_string(), "mint": m.token_fees.mint.to_string(), "burn": m.token_fees.burn.to_string(), "meta": m.token_fees.meta.to_string(), "initBurnPercent": m.token_fees.init_burn_percent, "initBurn": m.token_fees.init_burn().to_string() }, "tokenMetaMaxLogoBytes": crate::models::token::META_MAX_LOGO, "sobjV2": m.sobj_v2, "strictBalance": m.strict_balance, "minCoreVersion": m.min_core_version,
            "tokenTransferMaxRecipients": m.token_transfer_max_recipients,
            "tokenTickerSobjType": crate::models::token::TICKER_SOBJ_TYPE,
            "tokenTickerRule": "^[A-Z0-9]{3,10}$",
            "fees": { "staticFees": Value::Object(fees) },
            "vendorFieldLength": m.vendor_field_length, "multiPaymentLimit": m.multi_payment_limit, "htlcEnabled": m.htlc_enabled,
            "blockBurnAddress": m.block_burn_address,
            "ship11": m.tx_v2, "ship13": m.sobj_active, "ship11Blocks": m.schnorr_blocks,
            "aip11": m.tx_v2, "aip36": m.sobj_active, "aip37": m.schnorr_blocks,
        },
        "transactionPool": {
            "dynamicFees": dynamic_fees,
            "maxTransactionsInPool": st.mempool.max_size(), "maxBytesInPool": st.mempool.max_bytes(), "maxTransactionsPerSender": 150, "maxTransactionsPerRequest": 40,
            "maxTransactionAge": 2700, "maxTransactionBytes": 2_000_000,
        },
    } })))
}

/// `network.json` + `exceptions.json` + `milestones.json` + `genesisBlock.json` — exactly the crypto-networks files.
pub async fn configuration_crypto(State(st): State<Shared>) -> ApiResult {
    let genesis = crate::genesis::genesis_json(st.network.genesis_gz())?;
    Ok(Json(json!({ "data": {
        "network": *st.network.raw_network,
        "exceptions": *st.network.raw_exceptions,
        "milestones": *st.network.raw_milestones,
        "genesisBlock": genesis,
    } })))
}

fn static_fee_map(st: &Shared) -> Result<Map<String, Value>, Error> {
    let h = st.storage.get_last_height()?;
    Ok(st.network.static_fees(h).into_iter().map(|(name, _, fee)| (name.to_string(), json!(fee.to_string()))).collect())
}

fn token_market_json(m: &crate::config::Milestone) -> Value {
    let max = if m.token_market.max_open_orders == 0 { crate::rules::MAX_OPEN_ORDERS as u32 } else { m.token_market.max_open_orders };
    json!({ "enabled": m.token_market.enabled, "maxOpenOrders": max, "pricePerToken": m.token_market.price_per_token, "fees": { "sell": m.token_fees.sell.to_string(), "buy": m.token_fees.buy.to_string(), "cancel": m.token_fees.cancel.to_string() } })
}

fn masternodes_json(m: &crate::config::Milestone) -> Value {
    json!({ "enabled": m.masternodes.enabled, "collateralAmount": m.masternodes.collateral_amount.to_string() })
}

pub async fn transaction_fees(State(st): State<Shared>) -> ApiResult {
    use crate::models::sobj;
    let mut data = json!({ "1": Value::Object(static_fee_map(&st)?) });
    let m = st.network.milestone(last_height(&st)? + 1);
    if m.sobj_active {
        data["2"] = json!({ "sobjRegistration": sobj::FEE_REGISTER.to_string(), "sobjTickerRegistration": m.sobj_fees.ticker_register.to_string(), "sobjUpdate": sobj::FEE_UPDATE.to_string(), "sobjResignation": sobj::FEE_RESIGN.to_string() });
    }
    Ok(Json(json!({ "data": data })))
}

#[derive(Clone, Copy)]
struct FeeAgg {
    count: u64,
    sum: u64,
    max: u64,
    min: u64,
}

impl FeeAgg {
    const EMPTY: FeeAgg = FeeAgg { count: 0, sum: 0, max: 0, min: u64::MAX };

    fn add(&mut self, fee: u64) {
        self.count += 1;
        self.sum += fee;
        self.max = self.max.max(fee);
        self.min = self.min.min(fee);
    }

    fn json(&self) -> Value {
        json!({ "count": self.count, "avg": (self.sum / self.count.max(1)).to_string(), "max": self.max.to_string(), "min": self.min.to_string(), "sum": self.sum.to_string() })
    }
}

fn fee_name(type_: u16) -> String {
    FEE_NAMES.iter().find(|(_, t)| *t == type_).map(|(n, _)| n.to_string()).unwrap_or_else(|| type_.to_string())
}

fn types_json(stats: &std::collections::BTreeMap<(u32, u16), FeeAgg>) -> Value {
    let mut data: Map<String, Value> = Map::new();
    for ((group, type_), agg) in stats {
        data.entry(group.to_string()).or_insert_with(|| Value::Object(Map::new()))[fee_name(*type_)] = agg.json();
    }
    Value::Object(data)
}

/// Every transaction whose block timestamp is in `[from_ts, to_ts]`, oldest first, straight from the height-ordered index
/// (empty blocks are never decoded). `f(tx, block timestamp, height)`.
fn scan_transactions(st: &Shared, from_ts: u32, to_ts: u32, mut f: impl FnMut(&crate::models::Transaction, u32, u64)) -> Result<(), super::ApiError> {
    let Some(heights) = st.storage.heights_for_timestamps(Some(from_ts), Some(to_ts))? else { return Ok(()) };
    let mut cache = None;
    for entry in st.storage.transaction_index(None, heights, true) {
        let entry = entry?;
        if let Some((tx, ts)) = st.storage.transaction_at(&entry, &mut cache)? {
            f(&tx, ts, entry.height);
        }
    }
    Ok(())
}

/// Fee statistics over the last `days` (default 7): `avg/max/min/sum` per type (1–30 days, legacy shape), or with
/// `groupBy=day` one bucket per UTC calendar day (1–90 days, oldest first) computed in a single pass; closed days are cached.
pub async fn fees(State(st): State<Shared>, Query(q): Query<Params>) -> ApiResult {
    if q.get("groupBy").map(|g| g == "day").unwrap_or(false) {
        return fees_by_day(&st, &q);
    }
    let days = q.parse::<u32>("days").unwrap_or(7).clamp(1, 30);
    let since = st.network.now_epoch().saturating_sub(days * 86_400);
    let mut stats: std::collections::BTreeMap<(u32, u16), FeeAgg> = Default::default();
    scan_transactions(&st, since, u32::MAX, |tx, _, _| stats.entry((tx.type_group, tx.type_)).or_insert(FeeAgg::EMPTY).add(tx.fee))?;
    let mut data: Map<String, Value> = Map::new();
    for ((group, type_), agg) in &stats {
        let entry = json!({ "avg": (agg.sum / agg.count.max(1)).to_string(), "max": agg.max.to_string(), "min": agg.min.to_string(), "sum": agg.sum.to_string() });
        data.entry(group.to_string()).or_insert_with(|| Value::Object(Map::new()))[fee_name(*type_)] = entry;
    }
    Ok(Json(json!({ "meta": { "days": days }, "data": Value::Object(data) })))
}

fn fees_by_day(st: &Shared, q: &Params) -> ApiResult {
    let days = q.parse::<i64>("days").unwrap_or(7).clamp(1, 90);
    let now_unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let today = now_unix - now_unix.rem_euclid(86_400);
    let first_day = today - (days - 1) * 86_400;
    // a day is closed (immutable) once it ended more than 10 minutes ago — safe past any live rollback window
    let closed_before = now_unix - 600;
    let mut out: Vec<Value> = Vec::with_capacity(days as usize);
    let cached: Vec<Option<Value>> = {
        let cache = st.fee_days_cache.lock().expect("fee cache poisoned");
        (0..days).map(|i| cache.get(&(first_day + i * 86_400)).cloned()).collect()
    };
    // scan only the uncached span (from the first missing day to today) in one pass
    let first_missing = cached.iter().position(|c| c.is_none()).map(|i| first_day + i as i64 * 86_400);
    let mut buckets: std::collections::BTreeMap<i64, (u64, u64, std::collections::BTreeSet<u64>, std::collections::BTreeMap<(u32, u16), FeeAgg>)> = Default::default();
    if let Some(start) = first_missing {
        let from_ts = st.network.unix_to_epoch(start.max(st.network.epoch_unix));
        scan_transactions(st, from_ts, u32::MAX, |tx, ts, height| {
            let unix = st.network.epoch_to_unix(ts);
            let day = unix - unix.rem_euclid(86_400);
            let b = buckets.entry(day).or_default();
            b.0 += 1;
            b.1 += tx.fee;
            b.2.insert(height);
            b.3.entry((tx.type_group, tx.type_)).or_insert(FeeAgg::EMPTY).add(tx.fee);
        })?;
    }
    let mut cache = st.fee_days_cache.lock().expect("fee cache poisoned");
    for (i, c) in cached.into_iter().enumerate() {
        let day = first_day + i as i64 * 86_400;
        let v = match c {
            Some(v) => v,
            None => {
                let (count, sum, blocks, types) = buckets.remove(&day).unwrap_or_default();
                let v = json!({
                    "day": &human_time(day)[..10],
                    "from": day,
                    "to": day + 86_400,
                    "count": count,
                    "sum": sum.to_string(),
                    "blocks": blocks.len(),
                    "types": types_json(&types),
                });
                if day + 86_400 < closed_before {
                    cache.insert(day, v.clone());
                }
                v
            }
        };
        out.push(v);
    }
    Ok(Json(json!({ "meta": { "days": days, "groupBy": "day", "epoch": st.network.epoch_unix, "cachedDays": cache.len() }, "data": out })))
}

pub async fn transaction_types(State(st): State<Shared>) -> ApiResult {
    let core: Map<String, Value> = [
        ("Transfer", 0), ("SecondSignature", 1), ("DelegateRegistration", 2), ("Vote", 3), ("MultiSignature", 4), ("Ipfs", 5), ("Ntfry", 5),
        ("MultiPayment", 6), ("DelegateResignation", 7), ("HtlcLock", 8), ("HtlcClaim", 9), ("HtlcRefund", 10),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), json!(v)))
    .collect();
    // legacy-compatible type map: business/bridgechain names before sobj activation, SmartObject after it
    let sobj_on = st.network.milestone(last_height(&st)? + 1).sobj_active;
    let sobj_types: Map<String, Value> = if sobj_on {
        [("SmartObject", json!(6))].into_iter().map(|(k, v)| (k.to_string(), v)).collect()
    } else {
        [
            ("BusinessRegistration", 0), ("BusinessResignation", 1), ("BusinessUpdate", 2),
            ("BridgechainRegistration", 3), ("BridgechainResignation", 4), ("BridgechainUpdate", 5),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), json!(v)))
        .collect()
    };
    let mut data = json!({ "1": Value::Object(core), "2": Value::Object(sobj_types) });
    if st.network.milestone(last_height(&st)? + 1).tokens {
        data["3"] = json!({ "TokenInit": 0, "TokenTransfer": 1, "TokenMint": 2, "TokenBurn": 3, "TokenMeta": 4 });
        if st.network.milestone(last_height(&st)? + 1).token_market.enabled {
            data["3"]["TokenSell"] = json!(5);
            data["3"]["TokenBuy"] = json!(6);
            data["3"]["TokenCancel"] = json!(7);
            if st.network.milestone(last_height(&st)? + 1).token_market.price_per_token {
                data["3"]["TokenSellV2"] = json!(8);
            }
        }
    }
    if st.network.milestone(last_height(&st)? + 1).nft.enabled {
        data["4"] = json!({ "NftMint": 0, "NftTransfer": 1, "NftBurn": 2 });
        if st.network.milestone(last_height(&st)? + 1).nft.market {
            data["4"]["NftSell"] = json!(4);
            data["4"]["NftBuy"] = json!(5);
            data["4"]["NftCancel"] = json!(6);
        }
    }
    Ok(Json(json!({ "data": data })))
}

pub async fn transaction_schemas() -> ApiResult {
    let schemas: Value = serde_json::from_str(SCHEMAS_JSON).map_err(Error::Json)?;
    Ok(Json(json!({ "data": schemas })))
}

fn legacy_peer(ip: &str, port: u16, version: &str, height: u64, latency: u64) -> Value {
    json!({
        "ip": ip, "port": port,
        "ports": { "@smartholdem/core-api": 4003, "@smartholdem/core-webhooks": -1 },
        "version": version, "height": height, "latency": latency,
        "plugins": { "@smartholdem/core-api": { "port": 4003, "enabled": true, "estimateTotalCount": true } },
    })
}

fn peer_items(st: &Shared) -> Result<Vec<Value>, Error> {
    let h = st.storage.get_last_height()?;
    Ok(match &st.peer_table {
        Some(table) => table
            .snapshot()
            .into_iter()
            .filter(|p| p.successes > 0)
            .map(|p| legacy_peer(&p.ip, table.port(), &p.version, p.height, p.latency_ms))
            .collect(),
        None => st
            .peers
            .iter()
            .map(|p| legacy_peer(p.trim_start_matches("https://").trim_start_matches("http://").trim_end_matches('/'), 4001, "3.8.2", h, 0))
            .collect(),
    })
}

pub async fn peers(State(st): State<Shared>, Query(q): Query<Params>) -> ApiResult {
    let mut items = peer_items(&st)?;
    if let Some(v) = q.get("version") {
        items.retain(|p| p["version"].as_str() == Some(v));
    }
    if let Some((field, asc)) = q.order() {
        items.sort_by(|a, b| {
            let (x, y) = (a[field].as_u64().unwrap_or(0), b[field].as_u64().unwrap_or(0));
            if asc { x.cmp(&y) } else { y.cmp(&x) }
        });
    }
    let (total, page) = slice_page(items, &q);
    Ok(Json(paginate("/peers", &q, total, page)))
}

pub async fn peer_by_ip(State(st): State<Shared>, Path(ip): Path<String>) -> ApiResult {
    let item = peer_items(&st)?.into_iter().find(|p| p["ip"].as_str() == Some(ip.as_str())).ok_or_else(|| not_found("Peer"))?;
    Ok(Json(json!({ "data": item })))
}

/// sth-core extension: live health table of every known peer (latency history, failures, ban state).
pub async fn peer_dashboard(State(st): State<Shared>, Query(q): Query<Params>) -> ApiResult {
    let now = Instant::now();
    let local = last_height(&st)?;
    let mut items: Vec<Value> = Vec::new();
    let mut meta: Map<String, Value> = Map::new();
    if let Some(iroh) = &st.iroh {
        meta.insert("irohEndpointId".into(), json!(iroh.id().to_string()));
        meta.insert("irohPeers".into(), json!(iroh.peers.len()));
        meta.insert("gateways".into(), json!(iroh.peers.gateways()));
        for p in iroh.peers.snapshot() {
            items.push(json!({
                "id": p.id.to_string(), "source": "iroh", "height": p.height, "latency": p.latency_ms, "gateway": p.gateway,
                "neighbor": p.neighbor, "messages": p.messages, "failures": p.failures,
                "nodeType": p.node_type, "prunedBelow": (p.pruned_below > 0).then_some(p.pruned_below),
                "lastSeen": now.saturating_duration_since(p.last_seen).as_secs(),
                "state": if p.neighbor { "neighbor" } else { "known" },
            }));
        }
    }
    let Some(table) = &st.peer_table else {
        let (total, page) = slice_page(items, &q);
        let mut out = paginate("/node/peers", &q, total, page);
        for (k, v) in meta {
            out["meta"][k] = v;
        }
        return Ok(Json(out));
    };
    let best = table.best_height();
    let legacy: Vec<Value> = table
        .snapshot()
        .into_iter()
        .map(|p| {
            let banned = p.is_banned(now);
            json!({
                "ip": p.ip, "port": table.port(), "source": "legacy", "version": p.version,
                // TS core 3 nodes are always full; a PQ Node says `light` with a marker plugin
                "nodeType": if p.successes == 0 { None } else if p.light { Some("light") } else { Some("full") },
                "height": p.height, "lag": best.saturating_sub(p.height),
                "latency": p.latency_ms, "latencyHistory": p.latency_history,
                "score": p.score(best),
                "blocksLatency": p.blocks_latency_ms, "blocksLimit": p.blocks_limit(), "blocksFailures": p.blocks_failures,
                "blocksParkedFor": p.blocks_parked_until.filter(|t| *t > now).map(|t| t.saturating_duration_since(now).as_secs()),
                "successes": p.successes, "failures": p.failures, "totalFailures": p.total_failures,
                "lastSeen": p.last_ok.map(|t| now.saturating_duration_since(t).as_secs()),
                "state": if banned { "banned" } else if p.successes == 0 { "unknown" } else { "ok" },
                "bannedFor": p.banned_until.filter(|_| banned).map(|t| t.saturating_duration_since(now).as_secs()),
            })
        })
        .collect();
    items.extend(legacy);
    let (total, page) = slice_page(items, &q);
    let mut out = paginate("/node/peers", &q, total, page);
    for (k, v) in meta {
        out["meta"][k] = v;
    }
    out["meta"]["alive"] = json!(table.alive());
    out["meta"]["known"] = json!(table.len());
    out["meta"]["bestHeight"] = json!(best);
    out["meta"]["localHeight"] = json!(local);
    let kinds = |t: &str| out["data"].as_array().map_or(0, |a| a.iter().filter(|p| p["nodeType"] == t).count());
    (out["meta"]["fullPeers"], out["meta"]["lightPeers"]) = (json!(kinds("full")), json!(kinds("light")));
    Ok(Json(out))
}

/// sth-core extension: delegate module state (delegates, next slot, last forged block, skipped slots).
pub async fn forging(State(st): State<Shared>) -> ApiResult {
    let Some(status) = &st.forging else {
        return Ok(Json(json!({ "data": { "enabled": false } })));
    };
    let snapshot = status.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut data = serde_json::to_value(snapshot).map_err(Error::Json)?;
    data["enabled"] = json!(true);
    data["height"] = json!(last_height(&st)?);
    Ok(Json(json!({ "data": data })))
}

