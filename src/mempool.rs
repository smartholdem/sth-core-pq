//! Author: TechnoL0g
//!
//! In-memory transaction pool with legacy-compatible admission checks and best-effort
//! relaying to the legacy node pool (until iroh gossip takes over in Phase 5).

use crate::antispam::{AntiSpam, AntiSpamConfig, Gate, TxOrigin};
use crate::config::Network;
use crate::crypto::{address_from_public_key, transaction_id, validate_address, verify_transaction_signature};
use crate::models::{tx_type, Transaction, TYPE_GROUP_CORE};
use crate::p2p_legacy::PeerTable;
use crate::storage::Storage;
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

/// Result of `POST /api/transactions` in the legacy `{ accept, broadcast, excess, invalid }` shape.
#[derive(Debug, Default, Serialize)]
pub struct PoolResponse {
    pub accept: Vec<String>,
    pub broadcast: Vec<String>,
    pub excess: Vec<String>,
    pub invalid: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PoolError {
    #[serde(rename = "type")]
    pub type_: String,
    pub message: String,
}

pub struct Mempool {
    txs: RwLock<HashMap<String, Transaction>>,
    /// Entry / last-relay heights per pending id (TTL + re-broadcast); written under the `txs` lock order txs → meta.
    meta: std::sync::Mutex<HashMap<String, PendingMeta>>,
    storage: Arc<Storage>,
    network: Network,
    relay_nodes: Vec<String>,
    peers: Option<Arc<PeerTable>>,
    relay_fanout: usize,
    client: reqwest::Client,
    max_size: usize,
    max_bytes: usize,
    bytes: std::sync::atomic::AtomicUsize,
    dynamic_fees: crate::node_config::DynamicFeesConfig,
    /// Whether the legacy peers' pools run dynamic fees (else they take exactly the static fee) — fee advisor only.
    legacy_dynamic_fees: bool,
    /// Legacy `maxTransactionAge`: a pending transaction older than this many blocks is dropped (0 = never).
    max_age_blocks: u64,
    /// Pending transactions are re-relayed (legacy P2P + iroh gossip) every this many blocks (0 = never).
    rebroadcast_blocks: u64,
    /// Core transactions refused with `ERR_LOW_FEE` since start (metrics page).
    low_fee_rejected: std::sync::atomic::AtomicU64,
    /// Pending transactions dropped by age / `expiration` since start.
    expired: std::sync::atomic::AtomicU64,
    /// Accepted transactions, for other transports (iroh gossip) to re-publish.
    events: tokio::sync::broadcast::Sender<Vec<Transaction>>,
    /// Pending transactions re-relayed after `rebroadcast_blocks` (gossip re-publishes them without the seen-filter).
    rebroadcasts: tokio::sync::broadcast::Sender<Vec<Transaction>>,
    /// Flood policy (`mempool.antispam`): per-sender caps, per-peer budgets / bans, replace-by-fee.
    antispam: AntiSpam,
}

/// `Mempool::validate` verdict: relay or keep local, the same-nonce pending id it replaces, the ids it evicts (RBF).
struct Admit {
    broadcast: bool,
    replaces: Option<String>,
    evicts: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
struct PendingMeta {
    entered: u64,
    relayed: u64,
}

/// Why `prune` dropped a pending transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropReason {
    Forged,
    StaleNonce,
    Expired,
    Aged,
}

impl Mempool {
    pub fn new(storage: Arc<Storage>, relay_nodes: Vec<String>, max_size: usize) -> Self {
        Self::build(storage, relay_nodes, None, 0, max_size)
    }

    /// Mempool that relays over the legacy P2P peer table before falling back to REST nodes.
    pub fn with_p2p(storage: Arc<Storage>, relay_nodes: Vec<String>, peers: Arc<PeerTable>, relay_fanout: usize, max_size: usize) -> Self {
        Self::build(storage, relay_nodes, Some(peers), relay_fanout, max_size)
    }

    pub fn max_size(&self) -> usize {
        self.max_size
    }

    /// Byte budget of the pool (wire size of all pending transactions); v3 transactions weigh ~2.5 KB each.
    pub fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes.max(1);
        self
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub fn bytes(&self) -> usize {
        self.bytes.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Per-node fee policy for core transactions (legacy `dynamicFees`); blocks are never judged by it.
    pub fn with_dynamic_fees(mut self, cfg: crate::node_config::DynamicFeesConfig) -> Self {
        self.dynamic_fees = cfg;
        self
    }

    pub fn dynamic_fees(&self) -> &crate::node_config::DynamicFeesConfig {
        &self.dynamic_fees
    }

    /// Fee advisor: do the legacy peers run dynamic fees? (`mempool.legacy_dynamic_fees`, default false = static fee).
    pub fn with_legacy_dynamic_fees(mut self, on: bool) -> Self {
        self.legacy_dynamic_fees = on;
        self
    }

    pub fn legacy_dynamic_fees(&self) -> bool {
        self.legacy_dynamic_fees
    }

    pub fn with_antispam(mut self, cfg: AntiSpamConfig) -> Self {
        self.antispam = AntiSpam::new(cfg);
        self
    }

    pub fn antispam(&self) -> &AntiSpam {
        &self.antispam
    }

    /// Senders with the most pending transactions (metrics page `antispam.topSenders`).
    pub async fn top_senders(&self, n: usize) -> Vec<serde_json::Value> {
        let pool = self.txs.read().await;
        let mut by_sender: HashMap<&str, (usize, usize)> = HashMap::new();
        for t in pool.values() {
            let e = by_sender.entry(t.sender_public_key.as_str()).or_default();
            e.0 += 1;
            e.1 += self.tx_size(t);
        }
        let mut v: Vec<(&str, (usize, usize))> = by_sender.into_iter().collect();
        v.sort_by(|a, b| b.1 .0.cmp(&a.1 .0).then_with(|| b.1 .1.cmp(&a.1 .1)));
        v.into_iter()
            .take(n)
            .map(|(pk, (count, bytes))| {
                let address = address_from_public_key(pk, self.network.pubkey_hash).unwrap_or_else(|_| pk.to_string());
                serde_json::json!({ "address": address, "pending": count, "bytes": bytes })
            })
            .collect()
    }

    /// Fee the legacy (Core 3.8.2) pools demand for this core transaction: exactly the static fee, or the dynamic
    /// minimum when `legacy_dynamic_fees` is on. `None` for PQ / token / SmartObject transactions (never enter legacy pools).
    pub fn legacy_min_fee(&self, tx: &Transaction) -> Option<u64> {
        if tx.type_group != TYPE_GROUP_CORE || tx.is_pq() {
            return None;
        }
        let tip = self.storage.get_last_height().unwrap_or(0);
        let ms = self.storage.network().milestone(tip + 1);
        let name = crate::config::FEE_NAMES.iter().find(|(_, t)| *t == tx.type_).map(|(n, _)| *n).unwrap_or("");
        let min = if self.legacy_dynamic_fees {
            let df = crate::node_config::DynamicFeesConfig::default();
            df.min_fee(name, self.tx_size(tx), df.min_fee_pool)
        } else {
            ms.static_fee_for_type(tx.type_)
        };
        (min > 0).then_some(min)
    }

    /// Fee the legacy pools demand for a plain transfer (metrics page).
    pub fn legacy_min_transfer_fee(&self) -> u64 {
        let tip = self.storage.get_last_height().unwrap_or(0);
        if self.legacy_dynamic_fees {
            let df = crate::node_config::DynamicFeesConfig::default();
            df.min_fee("transfer", Self::TRANSFER_WIRE_BYTES, df.min_fee_pool)
        } else {
            self.storage.network().milestone(tip + 1).static_fee("transfer")
        }
    }

    /// Fee advisor: `{ fee, legacyMinFee, legacyDynamicFees, message }` when the legacy pools will refuse this fee, so
    /// only PQ delegates forge the transaction (slower confirmation). `None` when every delegate will take it.
    pub fn fee_hint(&self, tx: &Transaction) -> Option<serde_json::Value> {
        let min = self.legacy_min_fee(tx)?;
        let refused = if self.legacy_dynamic_fees { tx.fee < min } else { tx.fee != min };
        if !refused {
            return None;
        }
        let why = if tx.fee < min { format!("is below the legacy pool minimum {}", sth(min)) } else { format!("does not match the static fee {} the legacy pools demand", sth(min)) };
        let advice = if self.legacy_dynamic_fees { format!("use a fee of at least {}", sth(min)) } else { format!("use exactly {}", sth(min)) };
        Some(serde_json::json!({
            "fee": tx.fee.to_string(),
            "legacyMinFee": min.to_string(),
            "legacyDynamicFees": self.legacy_dynamic_fees,
            "message": format!("fee {} {why}: only PQ delegates will forge this transaction — {advice} to be forged by every delegate", sth(tx.fee)),
        }))
    }

    /// Pending transactions the legacy pools refuse for their fee (metrics page).
    pub async fn below_legacy_min(&self) -> usize {
        self.txs.read().await.values().filter(|t| self.fee_hint(t).is_some()).count()
    }

    pub fn low_fee_rejected(&self) -> u64 {
        self.low_fee_rejected.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Legacy `transactionPool.maxTransactionAge` (blocks); 0 disables the age limit.
    pub fn with_max_age_blocks(mut self, blocks: u64) -> Self {
        self.max_age_blocks = blocks;
        self
    }

    pub fn max_age_blocks(&self) -> u64 {
        self.max_age_blocks
    }

    /// Re-relay pending transactions every `blocks` blocks (0 disables).
    pub fn with_rebroadcast_blocks(mut self, blocks: u64) -> Self {
        self.rebroadcast_blocks = blocks;
        self
    }

    pub fn expired(&self) -> u64 {
        self.expired.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Stream of pending batches re-relayed after `rebroadcast_blocks` (no seen-filter on the gossip side).
    pub fn subscribe_rebroadcast(&self) -> tokio::sync::broadcast::Receiver<Vec<Transaction>> {
        self.rebroadcasts.subscribe()
    }

    /// Wire size of a plain v2 transfer without vendorField (59-byte common part + 33 payload + 64 signature).
    pub const TRANSFER_WIRE_BYTES: usize = 156;

    /// Fee a plain transfer needs to enter this node's pool right now (dynamic minimum or the static fee).
    pub fn min_transfer_fee(&self) -> u64 {
        let tip = self.storage.get_last_height().unwrap_or(0);
        let ms = self.storage.network().milestone(tip + 1);
        if self.dynamic_fees.enabled {
            self.dynamic_fees.min_fee("transfer", Self::TRANSFER_WIRE_BYTES, self.dynamic_fees.min_fee_pool)
        } else {
            ms.static_fee("transfer")
        }
    }

    /// Core v2 fee gate: dynamic `(addon + bytes) × rate` or exact static fee. Returns whether the transaction may be relayed.
    fn check_core_fee(&self, tx: &Transaction, size: usize, ms: &crate::config::Milestone) -> std::result::Result<bool, (String, String)> {
        if tx.type_group != TYPE_GROUP_CORE || tx.is_pq() {
            return Ok(true);
        }
        let name = crate::config::FEE_NAMES.iter().find(|(_, t)| *t == tx.type_).map(|(n, _)| *n).unwrap_or("");
        let df = &self.dynamic_fees;
        if !df.enabled {
            let static_fee = ms.static_fee_for_type(tx.type_);
            if tx.fee != static_fee {
                return Err(("ERR_LOW_FEE".into(), format!("Fee {} does not match the static fee {static_fee} of {name} (dynamic fees are disabled on this node)", tx.fee)));
            }
            return Ok(true);
        }
        let min_pool = df.min_fee(name, size, df.min_fee_pool);
        if tx.fee < min_pool {
            let addon = df.addon(name);
            return Err(("ERR_LOW_FEE".into(), format!("The fee {} is too low to enter the pool: minimum ({addon} + {size} bytes) × {} = {min_pool}", tx.fee, df.min_fee_pool)));
        }
        Ok(tx.fee >= df.min_fee(name, size, df.min_fee_broadcast))
    }

    /// Wire size of a transaction (falls back to the JSON length if it cannot be serialised).
    fn tx_size(&self, tx: &Transaction) -> usize {
        crate::crypto::serialize_transaction(tx, crate::crypto::SerializeOptions::default(), &self.network)
            .map(|b| b.len())
            .unwrap_or_else(|_| serde_json::to_string(tx).map(|s| s.len()).unwrap_or(0))
    }

    /// Stream of transaction batches accepted into the pool.
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<Vec<Transaction>> {
        self.events.subscribe()
    }

    fn build(storage: Arc<Storage>, relay_nodes: Vec<String>, peers: Option<Arc<PeerTable>>, relay_fanout: usize, max_size: usize) -> Self {
        let network = storage.network().clone();
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(15))
            .user_agent(concat!("sth-core/", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap_or_default();
        let (events, _) = tokio::sync::broadcast::channel(64);
        let (rebroadcasts, _) = tokio::sync::broadcast::channel(16);
        let defaults = crate::node_config::MempoolConfig::default();
        Self { txs: RwLock::new(HashMap::new()), meta: Default::default(), storage, network, relay_nodes, peers, relay_fanout, client, max_size, max_bytes: defaults.max_bytes, bytes: std::sync::atomic::AtomicUsize::new(0), dynamic_fees: Default::default(), legacy_dynamic_fees: false, max_age_blocks: defaults.max_age_blocks, rebroadcast_blocks: defaults.rebroadcast_blocks, low_fee_rejected: Default::default(), expired: Default::default(), events, rebroadcasts, antispam: AntiSpam::new(AntiSpamConfig::default()) }
    }

    pub async fn len(&self) -> usize {
        self.txs.read().await.len()
    }

    pub async fn get(&self, id: &str) -> Option<Transaction> {
        self.txs.read().await.get(id).cloned()
    }

    /// Pending transactions, insertion order is not kept.
    pub async fn all(&self) -> Vec<Transaction> {
        self.txs.read().await.values().cloned().collect()
    }

    /// Heights a pending transaction entered the pool and was last relayed at.
    pub fn pending_meta(&self, id: &str) -> Option<(u64, u64)> {
        self.meta.lock().unwrap_or_else(|e| e.into_inner()).get(id).map(|m| (m.entered, m.relayed))
    }

    /// Drop every pending transaction (or only `sender`'s); returns how many were removed. Operator action, no relay.
    pub async fn purge(&self, sender: Option<&str>) -> usize {
        let mut pool = self.txs.write().await;
        let ids: Vec<String> = pool
            .iter()
            .filter(|(_, t)| sender.map_or(true, |s| address_from_public_key(&t.sender_public_key, self.network.pubkey_hash).ok().as_deref() == Some(s)))
            .map(|(id, _)| id.clone())
            .collect();
        for id in &ids {
            self.remove_locked(&mut pool, id);
        }
        if !ids.is_empty() {
            tracing::warn!(removed = ids.len(), sender = sender.unwrap_or("*"), "mempool purged by operator");
        }
        ids.len()
    }

    fn remove_locked(&self, pool: &mut HashMap<String, Transaction>, id: &str) -> Option<Transaction> {
        let t = pool.remove(id)?;
        self.bytes.fetch_sub(self.tx_size(&t).min(self.bytes()), std::sync::atomic::Ordering::Relaxed);
        self.meta.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
        Some(t)
    }

    /// Validate and admit transactions from the node's own clients; returns the legacy response plus per-id errors.
    pub async fn add_many(&self, incoming: Vec<Transaction>) -> (PoolResponse, HashMap<String, PoolError>) {
        self.add_many_from(incoming, &TxOrigin::Local).await
    }

    /// `add_many` with the peer the batch came from: the antispam gate (deny list, ban, per-minute budget) runs first
    /// and invalid transactions count against the peer.
    pub async fn add_many_from(&self, mut incoming: Vec<Transaction>, origin: &TxOrigin) -> (PoolResponse, HashMap<String, PoolError>) {
        let mut resp = PoolResponse::default();
        let mut errors = HashMap::new();
        match self.antispam.gate(origin, incoming.len()) {
            Gate::Allow(n) => incoming.truncate(n),
            Gate::Denied | Gate::Banned => {
                tracing::debug!(peer = origin.peer().unwrap_or("?"), dropped = incoming.len(), "antispam: batch dropped (denied / banned peer)");
                return (resp, errors);
            }
        }
        let tip = self.storage.get_last_height().unwrap_or(0);
        for mut tx in incoming {
            let id = match transaction_id(&tx) {
                Ok(id) => id,
                Err(e) => {
                    errors.insert("unknown".into(), PoolError { type_: "ERR_BAD_DATA".into(), message: e.to_string() });
                    resp.invalid.push("unknown".into());
                    continue;
                }
            };
            if let Some(given) = &tx.id {
                if given != &id {
                    errors.insert(given.clone(), PoolError { type_: "ERR_BAD_DATA".into(), message: format!("Transaction id {given} does not match its bytes ({id})") });
                    resp.invalid.push(given.clone());
                    continue;
                }
            }
            tx.id = Some(id.clone());
            if self.txs.read().await.contains_key(&id) {
                // the same transaction echoed back by a peer we relayed it to — routine, not worth a WARN
                tracing::debug!(%id, "transaction already in the pool (peer echo)");
                errors.insert(id.clone(), PoolError { type_: "ERR_DUPLICATE".into(), message: format!("Transaction {id} is already in the pool") });
                resp.invalid.push(id);
                continue;
            }
            let summary = describe(&tx, self.storage.network().pubkey_hash);
            match self.validate(&tx).await {
                Ok(Admit { broadcast, replaces, evicts }) => {
                    tracing::info!("Received transaction {summary} from {origin}");
                    if let Some(h) = self.fee_hint(&tx) {
                        tracing::info!(%id, fee = tx.fee, legacy_min_fee = h["legacyMinFee"].as_str().unwrap_or("?"), "fee advisor: legacy pools will refuse this fee — only PQ delegates will forge it");
                    }
                    tracing::debug!(tx = %serde_json::to_string(&tx).unwrap_or_default(), "transaction json");
                    let mut pool = self.txs.write().await;
                    if let Some(old) = replaces.as_deref().and_then(|old| self.remove_locked(&mut pool, old)) {
                        tracing::info!(old = old.id.as_deref().unwrap_or("?"), old_fee = old.fee, new = %id, new_fee = tx.fee, nonce = tx.nonce.unwrap_or(0), "pending transaction replaced by the sender (same nonce, fee not lower)");
                    }
                    for victim in &evicts {
                        if let Some(old) = self.remove_locked(&mut pool, victim) {
                            self.antispam.note_evicted();
                            tracing::info!(evicted = %victim, evicted_fee = old.fee, new = %id, new_fee = tx.fee, "pool full: cheaper pending transaction evicted (replace-by-fee)");
                        }
                    }
                    self.bytes.fetch_add(self.tx_size(&tx), std::sync::atomic::Ordering::Relaxed);
                    pool.insert(id.clone(), tx);
                    self.meta.lock().unwrap_or_else(|e| e.into_inner()).insert(id.clone(), PendingMeta { entered: tip, relayed: tip });
                    drop(pool);
                    resp.accept.push(id.clone());
                    if broadcast {
                        resp.broadcast.push(id);
                    } else {
                        tracing::info!("Transaction {id} is kept local: fee below min_fee_broadcast");
                    }
                }
                Err((type_, message)) => {
                    if type_ == "ERR_LOW_FEE" {
                        self.low_fee_rejected.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    tracing::warn!("Rejected transaction {summary} from {origin}: {type_} {message}");
                    errors.insert(id.clone(), PoolError { type_, message });
                    resp.invalid.push(id);
                }
            }
        }
        let invalid = errors.values().filter(|e| AntiSpam::counts_as_invalid(&e.type_)).count() as u32;
        self.antispam.note_invalid(origin, invalid);
        if !resp.broadcast.is_empty() {
            let pool = self.txs.read().await;
            let accepted: Vec<Transaction> = resp.broadcast.iter().filter_map(|id| pool.get(id).cloned()).collect();
            drop(pool);
            let _ = self.events.send(accepted);
            self.relay(&resp.broadcast).await;
        }
        (resp, errors)
    }

    /// Whether the transaction may be relayed, the same-nonce pending id it replaces (a resend with a fee not lower than
    /// the pending one — RBF-lite) and, when the pool is full, the cheaper pending ids it evicts (replace-by-fee). Pool policy only.
    async fn validate(&self, tx: &Transaction) -> std::result::Result<Admit, (String, String)> {
        let id = tx.id.clone().unwrap_or_default();
        let pool = self.txs.read().await;
        if pool.contains_key(&id) {
            return Err(("ERR_DUPLICATE".into(), format!("Transaction {id} is already in the pool")));
        }
        let size = self.tx_size(tx);
        let need_slots = usize::from(pool.len() >= self.max_size);
        let need_bytes = (self.bytes() + size).saturating_sub(self.max_bytes);
        let evicts = if need_slots > 0 || need_bytes > 0 {
            if !self.antispam.replace_by_fee() {
                return Err(("ERR_POOL_FULL".into(), format!("Transaction pool is full ({} of {} transactions, {} of {} bytes)", pool.len(), self.max_size, self.bytes(), self.max_bytes)));
            }
            self.eviction_candidates(&pool, tx, size, need_slots, need_bytes)?
        } else {
            Vec::new()
        };
        if self.storage.get_transaction(&id).map_err(storage_err)?.is_some() {
            return Err(("ERR_FORGED".into(), format!("Transaction {id} is already forged")));
        }
        if !(tx.version == 2 || tx.is_pq()) || !(tx.type_group == TYPE_GROUP_CORE || tx.is_sobj() || tx.is_token() || tx.is_nft()) {
            return Err(("ERR_UNKNOWN".into(), "Only version 2 / 3 core, sObject, token and NFT transactions are supported".into()));
        }
        if let Some(n) = tx.network {
            if n != self.network.pubkey_hash {
                return Err(("ERR_WRONG_NETWORK".into(), format!("Transaction network {n} does not match {}", self.network.pubkey_hash)));
            }
        }
        let tip = self.storage.get_last_height().map_err(storage_err)?;
        let broadcast = self.check_core_fee(tx, size, self.storage.network().milestone(tip + 1))?;
        match verify_transaction_signature(tx) {
            Ok(true) => {}
            Ok(false) => return Err(("ERR_BAD_DATA".into(), "Transaction signature is invalid".into())),
            Err(e) => return Err(("ERR_BAD_DATA".into(), e.to_string())),
        }
        let sender = address_from_public_key(&tx.sender_public_key, self.network.pubkey_hash)
            .map_err(|e| ("ERR_BAD_DATA".into(), e.to_string()))?;
        for recipient in recipients(tx) {
            if !validate_address(recipient, self.network.pubkey_hash) {
                return Err(("ERR_BAD_DATA".into(), format!("Invalid recipient {recipient}")));
            }
        }
        self.antispam.check_wallets(&sender, recipients(tx).into_iter())?;

        let wallet = self.storage.get_wallet(&sender).map_err(storage_err)?;
        let (balance, nonce, second_pk) = wallet.as_ref().map(|w| (w.balance, w.nonce, w.second_public_key.clone())).unwrap_or((0, 0, None));
        let mut pending: Vec<&Transaction> = pool.values().filter(|p| p.sender_public_key == tx.sender_public_key).collect();
        pending.sort_by_key(|p| p.nonce.unwrap_or(0));
        // antispam: one address may not hoard the pool (a same-nonce replacement does not add to its count)
        if !pending.iter().any(|p| p.nonce == tx.nonce) {
            self.antispam.check_sender(&sender, pending.len(), pending.iter().map(|p| self.tx_size(p)).sum(), size)?;
        }
        // RBF-lite: the sender resends a nonce that is still pending here (stuck / fee bump) → replace when the fee is not lower
        let replaces = match tx.nonce {
            Some(n) => match pending.iter().find(|p| p.nonce == Some(n)) {
                Some(old) if tx.fee < old.fee => {
                    return Err(("ERR_BAD_NONCE".into(), format!("Sender {sender}: nonce {n} is already pending in this node's pool ({}) with fee {}; resend with a fee of at least {} to replace it", old.id.as_deref().unwrap_or("?"), old.fee, old.fee)));
                }
                Some(old) => old.id.clone(),
                None => None,
            },
            None => None,
        };
        pending.retain(|p| p.nonce != tx.nonce);
        let expected_nonce = nonce + 1 + pending.len() as u64;
        match tx.nonce {
            Some(_) if replaces.is_some() => {}
            Some(n) if n == expected_nonce => {}
            Some(n) => {
                let detail = if pending.is_empty() {
                    format!("chain nonce {nonce}, nothing pending")
                } else {
                    format!("chain nonce {nonce} + {} pending in this node's pool: {}–{}; resend a pending nonce with an equal or higher fee to replace it, see GET /api/transactions/unconfirmed?senderId={sender}", pending.len(), pending.first().and_then(|p| p.nonce).unwrap_or(0), pending.last().and_then(|p| p.nonce).unwrap_or(0))
                };
                return Err(("ERR_BAD_NONCE".into(), format!("Sender {sender}: nonce {n}, expected {expected_nonce} ({detail})")));
            }
            None => return Err(("ERR_BAD_NONCE".into(), "Transaction nonce is missing".into())),
        }
        // a registration still waiting in the pool already binds the sender's next transactions
        let pending_second_pk = pending
            .iter()
            .filter_map(|p| crate::rules::registered_second_key(p).ok().flatten())
            .next()
            .map(str::to_string);
        {
            // Quantum Shield stage B: a PQ registration waiting in the pool already locks the sender's next transactions
            let tip = self.storage.get_last_height().map_err(storage_err)?;
            let ms = self.storage.network().milestone(tip + 1);
            let pending_pq = pending.iter().find(|p| p.is_pq() && p.type_group == TYPE_GROUP_CORE && p.type_ == tx_type::SECOND_SIGNATURE).and_then(|p| {
                let a = p.asset.as_ref()?.signature.as_ref()?;
                Some(crate::crypto::pq::PqKey { algorithm: a.algorithm.unwrap_or(1), public_key: a.public_key.clone(), since: tip + 1 })
            });
            let view = crate::rules::PqWalletView {
                second_public_key: if pending_pq.is_some() { None } else { second_pk.as_deref().or(pending_second_pk.as_deref()) },
                pq_key: pending_pq.as_ref().or(wallet.as_ref().and_then(|w| w.pq_key.as_ref())),
                commitment: wallet.as_ref().and_then(|w| w.pq_commitment.as_ref()),
            };
            let code = |e: &str| if e.starts_with("ERR_PQ_") { e.split(':').next().unwrap_or("ERR_PQ").to_string() } else { "ERR_BAD_DATA".to_string() };
            crate::rules::check_pq(tx, ms, tip + 1, self.storage.network().pq_activation_height(), view).map_err(|e| (code(&e), e))?;
        }
        crate::rules::check_second_signature(tx, second_pk.as_deref().or(pending_second_pk.as_deref()))
            .map_err(|e| ("ERR_BAD_DATA".into(), e))?;
        crate::rules::registered_second_key(tx).map_err(|e| ("ERR_BAD_DATA".into(), e))?;
        if tx.is_token() {
            let height = self.storage.get_last_height().map_err(storage_err)?;
            let ms = self.storage.network().milestone(height + 1);
            if !ms.tokens {
                return Err(("ERR_UNKNOWN".into(), "Token transactions are not activated yet".into()));
            }
            let a = crate::rules::check_token_format(tx, ms).map_err(|e| ("ERR_BAD_DATA".into(), e))?;
            if tx.type_ == crate::models::token::INIT && pool.values().any(|p| p.type_ == crate::models::token::INIT && p.token_asset().is_some_and(|o| o.id == a.id)) {
                return Err(("ERR_PENDING".into(), "TokenInit for this id is already pending".into()));
            }
            let view = PoolTokenView { storage: &self.storage, pool: &pool, sender_pk: &tx.sender_public_key };
            crate::rules::check_token(tx, &a, &sender, &view).map_err(|e| ("ERR_APPLY".into(), e))?;
            crate::rules::check_token_reserved(tx, &a, &sender, &view, ms).map_err(|e| ("ERR_APPLY".into(), e))?;
        } else if tx.is_nft() {
            use crate::models::nft;
            let height = self.storage.get_last_height().map_err(storage_err)?;
            let ms = self.storage.network().milestone(height + 1);
            let code = |e: &str| e.split(':').next().filter(|c| !c.contains(' ') && c.contains('_')).unwrap_or("ERR_APPLY").to_string();
            let a = crate::nft::check_nft_format(tx, ms).map_err(|e| (code(&e), e))?;
            if let Some(r) = a.recipient_id.as_deref() {
                if !validate_address(r, self.network.pubkey_hash) {
                    return Err(("ERR_BAD_DATA".into(), format!("Invalid recipient {r}")));
                }
                self.antispam.check_wallets(&sender, std::iter::once(r))?;
            }
            // everything pending except the transaction this one replaces (same sender + nonce)
            let others: Vec<(u16, crate::models::NftAsset)> = pool
                .values()
                .filter(|p| !(p.sender_public_key == tx.sender_public_key && p.nonce == tx.nonce))
                .filter_map(|p| p.nft_asset().map(|o| (p.type_, o)))
                .collect();
            if tx.type_ == nft::MINT {
                // a mint is only valid while the sender still owns the ticker at its place in the block: with the ticker
                // on sale or being handed over that can change under it, and a block carrying such a mint would be invalid
                let on_sale = self.storage.get_sobject(&a.id).ok().flatten().is_some_and(|(_, rec)| rec.price.is_some());
                let moving = pending.iter().any(|p| p.sobj_asset().is_some_and(|e| e.registration_id.as_deref() == Some(a.id.as_str()) && matches!(e.action, crate::models::sobj::ACTION_TRANSFER | crate::models::sobj::ACTION_SELL)));
                if on_sale || moving {
                    return Err(("ERR_PENDING".into(), "The collection ticker is on sale or being transferred — cancel the sale (or wait for the transfer) before minting".into()));
                }
                let waiting: u32 = others.iter().filter(|(t, o)| *t == nft::MINT && o.id == a.id).map(|(_, o)| o.count.unwrap_or(0) as u32).sum();
                if waiting + a.count.unwrap_or(0) as u32 > ms.nft.pool_max_pending {
                    return Err(("pool_mint_limit".into(), format!("pool_mint_limit: {waiting} items of this collection are already waiting in the pool (limit {})", ms.nft.pool_max_pending)));
                }
            } else if others.iter().any(|(t, o)| *t != nft::MINT && o.id == a.id && o.serial == a.serial) {
                return Err(("ERR_PENDING".into(), "A transfer or burn of this NFT is already pending".into()));
            }
            let view = PoolNftView { storage: &self.storage, pending: &others };
            crate::nft::check_nft(tx, &a, &sender, &view, ms).map_err(|e| (code(&e), e))?;
        } else if tx.type_group != crate::models::TYPE_GROUP_CORE {
            if !tx.is_sobj() {
                return Err(("ERR_UNKNOWN".into(), format!("unsupported typeGroup {} type {}", tx.type_group, tx.type_)));
            }
            let height = self.storage.get_last_height().map_err(storage_err)?;
            if !self.storage.network().milestone(height + 1).sobj_active {
                return Err(("ERR_UNKNOWN".into(), "SmartObject transactions are not activated yet (milestone ship13 / sobj)".into()));
            }
            let mut wallet = self.storage.get_wallet(&sender).map_err(storage_err)?;
            if let Some(w) = wallet.as_mut() {
                // a purchase must be affordable after everything the sender already has in the pool
                w.balance = (w.balance as i128 - pending.iter().map(|p| self.spent(p)).sum::<i128>()).max(i64::MIN as i128) as i64;
            }
            let no_pending = Default::default();
            let taken = |name: &str, t: u8| self.storage.sobj_by_name(name, t).ok().flatten().is_some();
            let lookup = |reg: &str| self.storage.get_sobject(reg).ok().flatten();
            let supply = |id: &str| self.storage.token_state(id).ok().flatten().map(|s| s.supply);
            let nft_live = |id: &str| self.storage.nft_collection(id).ok().flatten().map_or(0, |c| c.live_count);
            crate::rules::check_sobj(tx, self.storage.network().milestone(height + 1), wallet.as_ref(), &no_pending, taken, lookup, supply, nft_live).map_err(|e| ("ERR_APPLY".into(), e))?;
            if let Some(e) = tx.sobj_asset().filter(|e| e.action == crate::models::sobj::ACTION_REGISTER) {
                let name = e.data.name.unwrap_or_default().to_lowercase();
                let clash = pool.values().any(|p| {
                    p.sobj_asset().is_some_and(|q| q.action == crate::models::sobj::ACTION_REGISTER && q.type_ == e.type_
                        && q.data.name.as_deref().map(str::to_lowercase) == Some(name.clone()))
                });
                if clash {
                    return Err(("ERR_PENDING".into(), format!("SmartObject registration for \"{name}\" already in the pool")));
                }
            }
        }
        let pending_spent: i128 = pending.iter().map(|p| self.spent(p)).sum();
        if (balance as i128) - pending_spent < self.spent(tx) {
            return Err(("ERR_LOW_BALANCE".into(), format!("Sender {sender} has insufficient balance")));
        }
        if tx.type_group == crate::models::TYPE_GROUP_CORE && tx.type_ == tx_type::TRANSFER && tx.recipient_id.is_none() {
            return Err(("ERR_BAD_DATA".into(), "Transfer without recipient".into()));
        }
        Ok(Admit { broadcast, replaces, evicts })
    }

    /// Replace-by-fee on a full pool: the cheapest pending transactions (fee per byte) that are their sender's LAST
    /// nonce (evicting a middle nonce would strand the rest) and not the new sender's own, until `need_slots` slots and
    /// `need_bytes` bytes are freed. Every victim must pay strictly less per byte than the newcomer.
    fn eviction_candidates(&self, pool: &HashMap<String, Transaction>, tx: &Transaction, size: usize, need_slots: usize, need_bytes: usize) -> std::result::Result<Vec<String>, (String, String)> {
        let rate = |fee: u64, bytes: usize| fee as f64 / bytes.max(1) as f64;
        let new_rate = rate(tx.fee, size);
        let mut last_nonce: HashMap<&str, u64> = HashMap::new();
        for p in pool.values() {
            let e = last_nonce.entry(p.sender_public_key.as_str()).or_default();
            *e = (*e).max(p.nonce.unwrap_or(0));
        }
        let mut candidates: Vec<(f64, usize, &String)> = pool
            .iter()
            .filter(|(_, p)| p.sender_public_key != tx.sender_public_key && last_nonce.get(p.sender_public_key.as_str()) == Some(&p.nonce.unwrap_or(0)))
            .map(|(id, p)| {
                let bytes = self.tx_size(p);
                (rate(p.fee, bytes), bytes, id)
            })
            .filter(|(r, _, _)| *r < new_rate)
            .collect();
        candidates.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let (mut slots, mut bytes, mut out) = (0usize, 0usize, Vec::new());
        for (_, b, id) in candidates {
            if slots >= need_slots && bytes >= need_bytes {
                break;
            }
            slots += 1;
            bytes += b;
            out.push(id.clone());
        }
        if slots >= need_slots && bytes >= need_bytes {
            Ok(out)
        } else {
            Err(("ERR_POOL_FULL".into(), format!("Transaction pool is full and the fee {} ({new_rate:.2} per byte) does not beat the cheapest pending transactions (replace-by-fee)", tx.fee)))
        }
    }

    /// Remove transactions the forger could not put into a block (`(id, reason)`): valid against the chain state,
    /// invalid at their place in the block. Left in the pool they would cost every delegate its slot.
    pub async fn evict(&self, refused: &[(String, String)]) {
        let mut pool = self.txs.write().await;
        for (id, reason) in refused {
            if let Some(t) = self.remove_locked(&mut pool, id) {
                self.expired.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tracing::warn!("Dropped pending transaction refused by block validation: {} — {reason}", describe(&t, self.network.pubkey_hash));
            }
        }
    }

    /// Housekeeping after every block: drop forged / stale-nonce / expired (`expiration` height) / aged
    /// (`max_age_blocks`, legacy `maxTransactionAge`) transactions and re-relay the rest every `rebroadcast_blocks`.
    pub async fn prune_confirmed(&self) {
        self.antispam.gc();
        let tip = self.storage.get_last_height().unwrap_or(0);
        let snapshot: Vec<(String, Transaction)> =
            self.txs.read().await.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let metas = self.meta.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut stale: Vec<(String, DropReason)> = Vec::new();
        let mut rebroadcast: Vec<String> = Vec::new();
        for (id, tx) in &snapshot {
            let forged = self.storage.get_transaction(id).ok().flatten().is_some();
            let stale_nonce = address_from_public_key(&tx.sender_public_key, self.network.pubkey_hash)
                .ok()
                .and_then(|a| self.storage.get_wallet(&a).ok().flatten())
                .map(|w| tx.nonce.unwrap_or(0) <= w.nonce)
                .unwrap_or(false);
            let entered = metas.get(id).map(|m| m.entered).unwrap_or(tip);
            let expired = tx.expiration.is_some_and(|e| e > 0 && u64::from(e) <= tip);
            let aged = self.max_age_blocks > 0 && tip.saturating_sub(entered) >= self.max_age_blocks;
            let reason = if forged { Some(DropReason::Forged) } else if stale_nonce { Some(DropReason::StaleNonce) } else if expired { Some(DropReason::Expired) } else if aged { Some(DropReason::Aged) } else { None };
            match reason {
                Some(r) => stale.push((id.clone(), r)),
                None if self.rebroadcast_blocks > 0 && tip.saturating_sub(metas.get(id).map(|m| m.relayed).unwrap_or(tip)) >= self.rebroadcast_blocks => rebroadcast.push(id.clone()),
                None => {}
            }
        }
        if !stale.is_empty() {
            let mut pool = self.txs.write().await;
            for (id, reason) in &stale {
                if let Some(t) = self.remove_locked(&mut pool, id) {
                    if matches!(reason, DropReason::Expired | DropReason::Aged) {
                        self.expired.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let entered = metas.get(id).map(|m| m.entered).unwrap_or(tip);
                        tracing::warn!(reason = ?reason, entered_height = entered, age_blocks = tip.saturating_sub(entered), "Dropped pending transaction never forged: {}", describe(&t, self.network.pubkey_hash));
                    }
                }
            }
            tracing::debug!(removed = stale.len(), "mempool pruned");
        }
        if !rebroadcast.is_empty() {
            {
                let mut metas = self.meta.lock().unwrap_or_else(|e| e.into_inner());
                for id in &rebroadcast {
                    if let Some(m) = metas.get_mut(id) {
                        m.relayed = tip;
                    }
                }
            }
            let txs: Vec<Transaction> = {
                let pool = self.txs.read().await;
                rebroadcast.iter().filter_map(|id| pool.get(id).cloned()).collect()
            };
            let oldest = rebroadcast.iter().filter_map(|id| metas.get(id).map(|m| m.entered)).min().unwrap_or(tip);
            tracing::info!(count = txs.len(), oldest_age_blocks = tip.saturating_sub(oldest), "re-broadcasting pending transactions the network has not forged yet");
            let _ = self.rebroadcasts.send(txs);
            self.relay(&rebroadcast).await;
        }
    }

    /// Best-effort forward so the transaction reaches the forging network: legacy P2P
    /// `postTransactions` (port 4001, IP peers) first, REST `POST /api/transactions` as fallback.
    async fn relay(&self, ids: &[String]) {
        let txs: Vec<Transaction> = {
            let pool = self.txs.read().await;
            ids.iter().filter_map(|id| pool.get(id).cloned()).collect()
        };
        let serialized: Vec<Vec<u8>> = txs
            .iter()
            .filter_map(|t| crate::crypto::serialize_transaction(t, crate::crypto::SerializeOptions::default(), &self.network).ok())
            .collect();
        if let Some(table) = &self.peers {
            let delivered = crate::p2p_legacy::broadcast(table, serialized, self.relay_fanout, std::time::Duration::from_secs(10)).await;
            if delivered > 0 {
                return;
            }
        }
        if self.relay_nodes.is_empty() {
            return;
        }
        let body = serde_json::json!({ "transactions": txs });
        for node in &self.relay_nodes {
            let url = format!("{node}/api/transactions");
            match self.client.post(&url).json(&body).send().await {
                Ok(r) if r.status().is_success() => {
                    tracing::info!(node, count = txs.len(), "transactions relayed to legacy network");
                    return;
                }
                Ok(r) => tracing::warn!(node, status = %r.status(), "relay rejected"),
                Err(e) => tracing::warn!(node, error = %e, "relay failed"),
            }
        }
    }
}

fn storage_err(e: crate::error::Error) -> (String, String) {
    ("ERR_UNKNOWN".into(), e.to_string())
}

fn recipients(tx: &Transaction) -> Vec<&str> {
    let mut out: Vec<&str> = tx.recipient_id.iter().map(|s| s.as_str()).collect();
    if let Some(p) = tx.asset.as_ref().and_then(|a| a.payments.as_ref()) {
        out.extend(p.iter().map(|p| p.recipient_id.as_str()));
    }
    out
}

impl Mempool {
    /// Total outflow of a transaction: amount + fee + multipayment sum + the price of an sObject buy (read from the order).
    fn spent(&self, tx: &Transaction) -> i128 {
        let payments: u128 = tx
            .asset
            .as_ref()
            .and_then(|a| a.payments.as_ref())
            .map(|p| p.iter().map(|x| x.amount as u128).sum())
            .unwrap_or(0);
        let buy_price = tx
            .sobj_asset()
            .filter(|e| e.action == crate::models::sobj::ACTION_BUY)
            .and_then(|e| self.storage.get_sobject(e.registration_id.as_deref()?).ok().flatten())
            .and_then(|(_, rec)| rec.price)
            .unwrap_or(0);
        let token_buy = tx
            .token_asset()
            .filter(|_| tx.type_group == crate::models::TYPE_GROUP_TOKEN && tx.type_ == crate::models::token::BUY)
            .and_then(|a| Some(self.storage.token_order(a.order_id.as_deref()?).ok().flatten()?.cost(a.amount.unwrap_or(0))))
            .unwrap_or(0);
        let nft_buy = tx.nft_asset().filter(|_| tx.type_ == crate::models::nft::BUY).and_then(|a| a.price).unwrap_or(0);
        tx.amount as i128 + tx.fee as i128 + payments as i128 + buy_price as i128 + token_buy as i128 + nft_buy as i128
    }
}

fn sth(amount: u64) -> String {
    format!("{}.{:08} STH", amount / 100_000_000, amount % 100_000_000)
}

/// One-line, human-readable summary for the log: type, sender → recipient, amount, fee, id.
/// SHIP-26 view for the mempool: storage state plus the mints / transfers already waiting in the pool.
struct PoolNftView<'a> {
    storage: &'a Storage,
    pending: &'a [(u16, crate::models::NftAsset)],
}

impl crate::nft::NftView for PoolNftView<'_> {
    fn collection(&self, id: &str) -> Option<crate::storage::NftCollection> {
        let mut c = self.storage.nft_collection(id).ok().flatten()?;
        // serials the waiting mints will take count against the cap
        c.last_serial += self.pending.iter().filter(|(t, o)| *t == crate::models::nft::MINT && o.id == id).map(|(_, o)| o.count.unwrap_or(0) as u32).sum::<u32>();
        Some(c)
    }
    fn collection_owner(&self, id: &str) -> Option<String> {
        self.storage.token_owner(id).ok().flatten()
    }
    fn item(&self, id: &str, serial: u32) -> Option<crate::storage::NftItem> {
        self.storage.nft_item(id, serial).ok().flatten()
    }
    fn wallet_count(&self, address: &str) -> u32 {
        let incoming: u32 = self
            .pending
            .iter()
            .filter(|(t, o)| *t != crate::models::nft::BURN && o.recipient_id.as_deref() == Some(address))
            .map(|(t, o)| if *t == crate::models::nft::MINT { o.count.unwrap_or(0) as u32 } else { 1 })
            .sum();
        self.storage.nft_wallet_count(address).unwrap_or(0) + incoming
    }
}

/// Token view for the mempool: storage state minus the sender's pending token spends.
struct PoolTokenView<'a> {
    storage: &'a crate::storage::Storage,
    pool: &'a HashMap<String, Transaction>,
    sender_pk: &'a str,
}

impl crate::rules::TokenView for PoolTokenView<'_> {
    fn token_owner(&self, id: &str) -> Option<String> {
        self.storage.token_owner(id).ok().flatten()
    }
    fn token_state(&self, id: &str) -> Option<crate::storage::TokenState> {
        self.storage.token_state(id).ok().flatten()
    }
    fn token_balance(&self, address: &str, id: &str) -> u64 {
        let on_chain = self.storage.get_wallet(address).ok().flatten().and_then(|w| w.tokens.get(id).copied()).unwrap_or(0);
        let pending: u64 = self
            .pool
            .values()
            .filter(|p| p.sender_public_key == self.sender_pk)
            .filter_map(|p| p.token_asset().filter(|a| a.id == id).map(|a| (p.type_, a)))
            .map(|(t, a)| match t {
                crate::models::token::TRANSFER => a.transfers.unwrap_or_default().iter().map(|i| i.amount).sum(),
                crate::models::token::BURN | crate::models::token::SELL | crate::models::token::SELL_V2 => a.amount.unwrap_or(0),
                _ => 0,
            })
            .sum();
        on_chain.saturating_sub(pending)
    }
    /// Storage order with every pending pool sell / buy / cancel applied (any sender).
    fn order(&self, id: &str) -> Option<crate::storage::TokenOrder> {
        use crate::models::token;
        let mut order = self.storage.token_order(id).ok().flatten().or_else(|| {
            let p = self.pool.get(id)?;
            let a = p.token_asset().filter(|_| token::is_sell(p.type_))?;
            let seller = crate::crypto::address_from_public_key(&p.sender_public_key, self.storage.network().pubkey_hash).ok()?;
            let unit = token::price_unit(p.type_, self.storage.token_state(&a.id).ok().flatten().map_or(0, |s| s.decimals));
            Some(crate::storage::TokenOrder { id: id.to_string(), token_id: a.id, seller, amount: a.amount.unwrap_or(0), filled: 0, price: a.price.unwrap_or(0), unit, height: 0, closed: None, fills: Vec::new() })
        })?;
        for p in self.pool.values() {
            let Some(a) = p.token_asset().filter(|a| a.order_id.as_deref() == Some(id)) else { continue };
            match p.type_ {
                token::BUY => {
                    order.filled = order.filled.saturating_add(a.amount.unwrap_or(0)).min(order.amount);
                    if order.filled >= order.amount {
                        order.closed = Some(u64::MAX);
                    }
                }
                token::CANCEL => order.closed = Some(u64::MAX),
                _ => {}
            }
        }
        Some(order)
    }
    fn open_orders(&self, seller: &str, token_id: &str) -> usize {
        let on_chain = self.storage.wallet_orders(seller).unwrap_or_default().into_iter().filter(|o| o.token_id == token_id).count();
        let pending = self.pool.values().filter(|p| p.sender_public_key == self.sender_pk && p.type_group == crate::models::TYPE_GROUP_TOKEN && crate::models::token::is_sell(p.type_) && p.token_asset().is_some_and(|a| a.id == token_id)).count();
        on_chain + pending
    }
    fn ticker_sobj(&self, id: &str) -> Option<(String, String, bool)> {
        let (owner, r) = self.storage.get_sobject(id).ok().flatten()?;
        (r.type_ == crate::models::token::TICKER_SOBJ_TYPE).then(|| (owner, r.data.name.unwrap_or_default(), r.resigned))
    }
}

fn describe(tx: &Transaction, pubkey_hash: u8) -> String {
    use crate::models::tx_type;
    let from = crate::crypto::address_from_public_key(&tx.sender_public_key, pubkey_hash).unwrap_or_else(|_| "?".into());
    let id = tx.id.as_deref().unwrap_or("?");
    let kind = if let Some(a) = tx.token_asset() {
        format!("Token[{}] {}", ["init", "transfer", "mint", "burn", "meta"].get(tx.type_ as usize).unwrap_or(&"?"), &a.id[..12])
    } else if let Some(a) = tx.nft_asset() {
        format!("Nft[{}] {}", ["mint", "transfer", "burn", "?", "sell", "buy", "cancel"].get(tx.type_ as usize).unwrap_or(&"?"), &a.id[..a.id.len().min(12)])
    } else if tx.is_sobj() {
        let a = tx.sobj_asset().unwrap_or_default();
        format!("SmartObject[{}] {}", ["register", "update", "resign"].get(a.action as usize).unwrap_or(&"?"), a.data.name.unwrap_or_default())
    } else {
        match tx.type_ {
            tx_type::TRANSFER => "Transfer".to_string(),
            tx_type::SECOND_SIGNATURE => "SecondSignature".into(),
            tx_type::DELEGATE_REGISTRATION => format!("DelegateRegistration {}", tx.asset.as_ref().and_then(|a| a.delegate.as_ref()).map(|d| d.username.as_str()).unwrap_or("?")),
            tx_type::VOTE => format!("Vote {}", tx.asset.as_ref().and_then(|a| a.votes.as_ref()).map(|v| v.join(",")).unwrap_or_default()),
            tx_type::MULTI_SIGNATURE => "MultiSignature".into(),
            tx_type::IPFS => "Ipfs".into(),
            tx_type::MULTI_PAYMENT => format!("MultiPayment x{}", tx.asset.as_ref().and_then(|a| a.payments.as_ref()).map(|p| p.len()).unwrap_or(0)),
            tx_type::DELEGATE_RESIGNATION => "DelegateResignation".into(),
            tx_type::HTLC_LOCK => "HtlcLock".into(),
            tx_type::HTLC_CLAIM => "HtlcClaim".into(),
            tx_type::HTLC_REFUND => "HtlcRefund".into(),
            t => format!("type {t}"),
        }
    };
    let total: u64 = match tx.type_ {
        tx_type::MULTI_PAYMENT => tx.asset.as_ref().and_then(|a| a.payments.as_ref()).map(|p| p.iter().map(|x| x.amount).sum()).unwrap_or(0),
        _ => tx.amount,
    };
    let to = tx.recipient_id.as_deref().unwrap_or("-");
    let memo = tx.vendor_field.as_deref().map(|v| format!(" memo=\"{v}\"")).unwrap_or_default();
    format!("{kind} {from} -> {to} amount={} fee={} nonce={} id={id}{memo}", sth(total), sth(tx.fee), tx.nonce.unwrap_or(0))
}
