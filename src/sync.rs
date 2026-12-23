//! Author: TechnoL0g
//!
//! Phase 3 — legacy bootstrap sync over the public REST API of existing SmartHoldem
//! nodes (port 4003 behind HTTPS), rate-limit aware.
//!
//! TEMPORARY: SmartHoldem nodes talk to each other over the dedicated P2P port
//! (`p2p.blocks.getBlocks` over WebSocket/protobuf); this module only exists to catch up
//! quickly with the chain. Phase 5 (iroh) replaces it.
//!
//! Pipeline: `[fetch ranges concurrently through NodePool] → mpsc → [verify + apply in order]`.
//! * `NodePool` enforces ≤4 req/s per node, ≤250 req/60 s per node, parks a node for 60 s on
//!   HTTP 429 and after 5 consecutive failures, and spreads workers over all nodes.
//! * Errors back off 1 s → 2 s → 4 s → 8 s → 16 s (max) before the next attempt.
//! * Every block is linked to the stored tip (`previousBlock == tip.id`), fully verified and
//!   applied atomically via `Storage::apply_block`, so Ctrl+C can never corrupt state and
//!   `sth-core sync` resumes from `get_last_height()`.

use crate::config::Network;
use crate::crypto::{block_id, verify_block};
use crate::error::{Error, Result};
use crate::models::{Block, Transaction};
use crate::node_pool::{Lease, NodePool, RateLimitConfig, API_WINDOW_LIMIT};
use crate::storage::Storage;
use futures::stream::{self, StreamExt};
use indicatif::{MultiProgress, ProgressBar, ProgressDrawTarget, ProgressState, ProgressStyle};
use rayon::prelude::*;
use reqwest::StatusCode;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Public legacy nodes (REST API reverse-proxied over HTTPS).
pub const NODES: &[&str] = &[
    "https://node0.smartholdem.io",
    "https://node1.smartholdem.io",
    "https://node2.smartholdem.io",
    "https://node3.smartholdem.io",
    "https://node4.smartholdem.io",
    "https://node5.smartholdem.io",
];

/// Hard limit of the legacy API (`limit` > 100 is rejected).
pub const MAX_API_LIMIT: u64 = 100;

#[derive(Debug, Clone)]
pub struct SyncConfig {
    pub nodes: Vec<String>,
    /// Blocks per range request (1..=100). 100 halves the request count vs. 50.
    pub batch_size: u64,
    /// Range requests in flight (spread over the pool by `NodePool`).
    pub concurrency: usize,
    pub request_timeout: Duration,
    /// Full cryptographic verification of every block (recommended). When off, only
    /// chain linkage and block ids are checked.
    pub verify: bool,
    /// Attempts per range before the sync aborts.
    pub max_attempts: u32,
    /// Keep following the chain after catching up.
    pub follow: bool,
    /// Hide the progress bar.
    pub quiet: bool,
    pub rate_limit: RateLimitConfig,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            nodes: NODES.iter().map(|s| s.to_string()).collect(),
            batch_size: MAX_API_LIMIT,
            concurrency: 8,
            request_timeout: Duration::from_secs(30),
            verify: true,
            max_attempts: 30,
            follow: false,
            quiet: false,
            rate_limit: RateLimitConfig::default(),
        }
    }
}

/// Last applied block (height 0 / no id = empty database).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainTip {
    pub height: u64,
    pub id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SyncReport {
    pub start_height: u64,
    pub end_height: u64,
    pub network_height: u64,
    pub blocks_applied: u64,
    pub elapsed: Duration,
    pub interrupted: bool,
}

#[derive(Deserialize)]
struct ApiList<T> {
    data: Vec<T>,
}

#[derive(Deserialize)]
struct ApiItem<T> {
    data: T,
}

#[derive(Deserialize)]
struct BlockchainInfo {
    block: BlockchainTip,
}

#[derive(Deserialize)]
struct BlockchainTip {
    height: u64,
}

enum Outcome {
    Finished,
    Interrupted,
}

/// Request failure classes that drive the retry policy.
enum RequestError {
    RateLimited,
    Transient(Error),
}

pub struct Syncer {
    cfg: SyncConfig,
    client: reqwest::Client,
    storage: Arc<Storage>,
    network: Network,
    pool: NodePool,
    multi: MultiProgress,
    bar: ProgressBar,
    status: ProgressBar,
}

impl Syncer {
    pub fn new(storage: Arc<Storage>, cfg: SyncConfig) -> Result<Self> {
        if cfg.nodes.is_empty() {
            return Err(Error::Sync("node pool is empty".into()));
        }
        let cfg = SyncConfig {
            batch_size: cfg.batch_size.clamp(1, MAX_API_LIMIT),
            concurrency: cfg.concurrency.max(1),
            max_attempts: cfg.max_attempts.max(1),
            ..cfg
        };
        let client = reqwest::Client::builder()
            .timeout(cfg.request_timeout)
            .connect_timeout(Duration::from_secs(10))
            .user_agent(concat!("sth-core/", env!("CARGO_PKG_VERSION")))
            .build()?;
        let pool = NodePool::new(&cfg.nodes, cfg.rate_limit.clone());

        let multi = if cfg.quiet {
            MultiProgress::with_draw_target(ProgressDrawTarget::hidden())
        } else {
            MultiProgress::new()
        };
        let bar = multi.add(ProgressBar::new(0));
        bar.set_style(progress_style("Syncing")?);
        let status = multi.add(ProgressBar::new(0));
        status.set_style(
            ProgressStyle::with_template("{msg}").map_err(|e| Error::Sync(format!("status template: {e}")))?,
        );
        let network = storage.network().clone();
        Ok(Self { cfg, client, storage, network, pool, multi, bar, status })
    }

    /// Current tip from Sled.
    pub fn local_tip(&self) -> Result<ChainTip> {
        Ok(match self.storage.get_last_block()? {
            Some(b) => ChainTip { height: b.height, id: b.id },
            None => ChainTip { height: 0, id: None },
        })
    }

    /// Highest height reported by any reachable node (one request per node).
    pub async fn fetch_network_height(&self) -> Result<u64> {
        let mut best: Option<u64> = None;
        for _ in 0..self.pool.len() {
            let lease = self.pool.acquire().await;
            tokio::time::sleep_until(lease.slot.into()).await;
            let url = format!("{}/api/blockchain", lease.url);
            match self.get_json::<ApiItem<BlockchainInfo>>(&url).await {
                Ok(info) => {
                    self.pool.report_success(&lease);
                    let h = info.data.block.height;
                    best = Some(best.map_or(h, |b| b.max(h)));
                }
                Err(RequestError::RateLimited) => self.handle_429(&lease),
                Err(RequestError::Transient(e)) => {
                    self.pool.report_failure(&lease);
                    self.warn(format!("{}: cannot read network height: {e}", lease.host));
                }
            }
        }
        best.ok_or_else(|| Error::Sync("no node in the pool answered /api/blockchain".into()))
    }

    /// Sync to the network tip (and keep following it when `cfg.follow`).
    pub async fn run(self: Arc<Self>) -> Result<SyncReport> {
        let started = Instant::now();
        let start_tip = self.local_tip()?;
        let mut tip = start_tip.clone();
        let mut network_height = self.fetch_network_height().await?;
        let mut interrupted = false;

        self.bar.set_length(network_height.max(tip.height));
        self.bar.set_position(tip.height);
        self.bar.reset_eta();
        self.refresh_status();
        self.info(format!(
            "local height {} / network height {} ({} behind) | {} nodes, batch {}, concurrency {}, {} req/s per node, {}/{} per {}s window, verify={}",
            tip.height,
            network_height,
            network_height.saturating_sub(tip.height),
            self.pool.len(),
            self.cfg.batch_size,
            self.cfg.concurrency,
            self.cfg.rate_limit.per_node_rps,
            self.cfg.rate_limit.window_limit,
            API_WINDOW_LIMIT,
            self.cfg.rate_limit.window.as_secs(),
            self.cfg.verify
        ));

        loop {
            if tip.height < network_height {
                let (new_tip, outcome) = self.clone().sync_until(tip, network_height).await?;
                tip = new_tip;
                if matches!(outcome, Outcome::Interrupted) {
                    interrupted = true;
                    break;
                }
                // The chain kept growing while we were catching up.
                network_height = self.fetch_network_height().await.unwrap_or(network_height);
                if tip.height < network_height {
                    self.bar.set_length(network_height);
                    continue;
                }
            }
            if !self.cfg.follow {
                break;
            }
            // other paths (iroh gossip, forger) move the tip between polls
            if let Ok(local) = self.local_tip() {
                if local.height > tip.height {
                    tip = local;
                }
            }
            let blocktime = self.network.milestone(tip.height.max(1)).blocktime as u64;
            tokio::select! {
                _ = tokio::signal::ctrl_c() => { interrupted = true; break; }
                _ = tokio::time::sleep(Duration::from_secs(blocktime)) => {}
            }
            match self.fetch_network_height().await {
                Ok(h) if h > tip.height => {
                    network_height = h;
                    self.bar.set_length(h);
                }
                Ok(_) => {}
                Err(e) => self.warn(e.to_string()),
            }
        }

        self.status.finish_and_clear();
        self.bar.finish_and_clear();
        self.storage.flush()?;
        Ok(SyncReport {
            start_height: start_tip.height,
            end_height: tip.height,
            network_height,
            blocks_applied: tip.height.saturating_sub(start_tip.height),
            elapsed: started.elapsed(),
            interrupted,
        })
    }

    /// Download `(tip, target]` through the concurrent pipeline and apply in order.
    async fn sync_until(self: Arc<Self>, mut tip: ChainTip, target: u64) -> Result<(ChainTip, Outcome)> {
        let batch = self.cfg.batch_size;
        let ranges: Vec<(u64, u64)> = (tip.height + 1..=target)
            .step_by(batch as usize)
            .map(|from| (from, (from + batch - 1).min(target)))
            .collect();

        let (sender, mut receiver) = mpsc::channel::<Result<Vec<Block>>>(self.cfg.concurrency * 2);
        let fetcher = self.clone();
        let producer = tokio::spawn(async move {
            let concurrency = fetcher.cfg.concurrency;
            let mut batches = stream::iter(ranges)
                .map(|(from, to)| {
                    let f = fetcher.clone();
                    async move { f.fetch_range(from, to).await }
                })
                .buffered(concurrency);
            while let Some(res) = batches.next().await {
                let failed = res.is_err();
                if sender.send(res).await.is_err() || failed {
                    break;
                }
            }
        });

        let mut ctrl_c = Box::pin(tokio::signal::ctrl_c());
        let outcome = loop {
            tokio::select! {
                _ = &mut ctrl_c => {
                    self.info("SIGINT received — state is saved after every block; stopping (resume with `sth-core sync`)".to_string());
                    break Outcome::Interrupted;
                }
                next = receiver.recv() => match next {
                    None => break Outcome::Finished,
                    Some(Err(e)) => {
                        producer.abort();
                        return Err(e);
                    }
                    Some(Ok(blocks)) => {
                        // the chain may have advanced through another path meanwhile (iroh gossip, legacy push, our own
                        // forger): re-anchor on the local tip and drop the blocks we already have instead of failing
                        let local = self.local_tip()?;
                        if local.height > tip.height {
                            tip = local;
                        }
                        let blocks: Vec<Block> = blocks.into_iter().filter(|b| b.height > tip.height).collect();
                        if blocks.is_empty() {
                            continue;
                        }
                        tip = match self.apply_batch(tip.clone(), blocks).await {
                            Ok(t) => t,
                            Err(e) => {
                                producer.abort();
                                self.error(format!("chain validation failed, sync stopped: {e}"));
                                return Err(e);
                            }
                        };
                        self.bar.set_position(tip.height);
                        self.refresh_status();
                    }
                },
            }
        };
        producer.abort();
        Ok((tip, outcome))
    }

    /// Verify + apply a batch on the blocking pool; on failure re-fetch once from another node
    /// (protects against a single node serving a stale fork or a truncated page).
    async fn apply_batch(&self, tip: ChainTip, blocks: Vec<Block>) -> Result<ChainTip> {
        let from = blocks.first().map(|b| b.height).unwrap_or(tip.height + 1);
        let to = blocks.last().map(|b| b.height).unwrap_or(from);

        match self.apply_blocking(tip.clone(), blocks.clone()).await {
            Ok(t) => Ok(t),
            Err(Error::StaleTip(_)) => {
                // a block of this batch arrived through another path while we were applying: keep what is still new
                let local = self.local_tip()?;
                let rest: Vec<Block> = blocks.into_iter().filter(|b| b.height > local.height).collect();
                if rest.is_empty() {
                    self.info(format!("batch {from}-{to} already applied through another path (tip {})", local.height));
                    return Ok(local);
                }
                self.apply_blocking(local, rest).await
            }
            Err(e) => {
                self.warn(format!("batch {from}-{to} rejected ({e}); re-fetching from another node"));
                let retry = self.fetch_range(from, to).await?;
                self.apply_blocking(tip, retry).await
            }
        }
    }

    async fn apply_blocking(&self, tip: ChainTip, blocks: Vec<Block>) -> Result<ChainTip> {
        let storage = self.storage.clone();
        let network = self.network.clone();
        let verify = self.cfg.verify;
        tokio::task::spawn_blocking(move || apply_blocks(&storage, &network, &blocks, tip, verify))
            .await
            .map_err(|e| Error::Sync(format!("apply task failed: {e}")))?
    }

    // ------------------------------------------------------------------ HTTP

    /// Fetch blocks `[from, to]` (with transactions) with rate limiting, backoff and failover.
    async fn fetch_range(&self, from: u64, to: u64) -> Result<Vec<Block>> {
        let mut backoff_step: u32 = 0;
        let mut last_err: Option<Error> = None;
        for _attempt in 0..self.cfg.max_attempts {
            let lease = self.pool.acquire().await;
            tokio::time::sleep_until(lease.slot.into()).await;
            match self.fetch_range_from(&lease, from, to).await {
                Ok(blocks) => {
                    self.pool.report_success(&lease);
                    return Ok(blocks);
                }
                Err(RequestError::RateLimited) => {
                    self.handle_429(&lease);
                    last_err = Some(Error::Sync(format!("HTTP 429 from {}", lease.host)));
                }
                Err(RequestError::Transient(e)) => {
                    let (failures, switched) = self.pool.report_failure(&lease);
                    let delay = Duration::from_secs(1u64 << backoff_step.min(4));
                    backoff_step += 1;
                    match switched {
                        Some(next) => self.warn(format!(
                            "{}: blocks {from}-{to} failed ({e}); {failures} consecutive failures, switching to {next}",
                            lease.host
                        )),
                        None => self.warn(format!(
                            "{}: blocks {from}-{to} failed ({e}); failure {failures}/{}, retrying in {delay:?}",
                            lease.host, self.cfg.rate_limit.max_failures
                        )),
                    }
                    last_err = Some(e);
                    tokio::time::sleep(delay).await;
                }
            }
            self.refresh_status();
        }
        Err(last_err.unwrap_or_else(|| Error::Sync(format!("blocks {from}-{to}: gave up after {} attempts", self.cfg.max_attempts))))
    }

    async fn fetch_range_from(&self, lease: &Lease, from: u64, to: u64) -> std::result::Result<Vec<Block>, RequestError> {
        let url = format!(
            "{}/api/blocks?height.from={from}&height.to={to}&limit={}&orderBy=height:asc&transform=false",
            lease.url, self.cfg.batch_size
        );
        let mut blocks = self.get_json::<ApiList<Block>>(&url).await?.data;
        blocks.sort_by_key(|b| b.height);
        self.refresh_status();

        // Transactions of non-empty blocks: each request goes through the pool as well.
        for block in blocks.iter_mut().filter(|b| b.number_of_transactions > 0) {
            block.transactions = self.fetch_block_transactions(block).await?;
        }
        Ok(blocks)
    }

    /// All transactions of one block, paginated, sorted by `sequence`.
    async fn fetch_block_transactions(&self, block: &Block) -> std::result::Result<Vec<Transaction>, RequestError> {
        let id = block
            .id
            .as_deref()
            .ok_or_else(|| RequestError::Transient(Error::Sync(format!("block {} has no id", block.height))))?;
        let expected = block.number_of_transactions as usize;
        let mut all: Vec<Transaction> = Vec::with_capacity(expected.min(1_000));
        let mut page = 1u32;
        loop {
            let lease = self.pool.acquire().await;
            tokio::time::sleep_until(lease.slot.into()).await;
            let url = format!(
                "{}/api/blocks/{id}/transactions?transform=false&limit={MAX_API_LIMIT}&page={page}",
                lease.url
            );
            let chunk = match self.get_json::<ApiList<Transaction>>(&url).await {
                Ok(list) => {
                    self.pool.report_success(&lease);
                    list.data
                }
                Err(RequestError::RateLimited) => {
                    self.handle_429(&lease);
                    return Err(RequestError::RateLimited);
                }
                Err(RequestError::Transient(e)) => {
                    self.pool.report_failure(&lease);
                    return Err(RequestError::Transient(e));
                }
            };
            let n = chunk.len();
            all.extend(chunk);
            if n < MAX_API_LIMIT as usize || all.len() >= expected {
                break;
            }
            page += 1;
        }
        all.sort_by_key(|t| t.sequence.unwrap_or(u32::MAX));
        all.dedup_by(|a, b| a.id.is_some() && a.id == b.id);
        if all.len() != expected {
            return Err(RequestError::Transient(Error::Sync(format!(
                "block {} ({id}): got {} transactions, header says {expected}",
                block.height,
                all.len()
            ))));
        }
        Ok(all)
    }

    async fn get_json<T: DeserializeOwned>(&self, url: &str) -> std::result::Result<T, RequestError> {
        let resp = self.client.get(url).send().await.map_err(|e| RequestError::Transient(e.into()))?;
        let status = resp.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            return Err(RequestError::RateLimited);
        }
        if !status.is_success() {
            return Err(RequestError::Transient(Error::Sync(format!("HTTP {status} from {url}"))));
        }
        resp.json::<T>().await.map_err(|e| RequestError::Transient(e.into()))
    }

    fn handle_429(&self, lease: &Lease) {
        let next = self.pool.report_rate_limited(lease).unwrap_or_else(|| "(all nodes parked)".into());
        self.warn(format!(
            "Rate limit hit on {}, switching to {next}, waiting {}s",
            lease.host,
            self.cfg.rate_limit.ban_on_429.as_secs()
        ));
        self.refresh_status();
    }

    // --------------------------------------------------------------- output

    /// `Current node: node2.smartholdem.io | Requests: 180/300`
    fn refresh_status(&self) {
        let s = self.pool.status();
        let parked = if s.parked_nodes > 0 { format!(" | Parked nodes: {}", s.parked_nodes) } else { String::new() };
        self.status.set_message(format!(
            "Current node: {} | Requests: {}/{API_WINDOW_LIMIT}{parked}",
            s.host, s.requests_in_window
        ));
    }

    fn info(&self, msg: String) {
        self.multi.suspend(|| tracing::info!("{msg}"));
    }

    fn warn(&self, msg: String) {
        self.multi.suspend(|| tracing::warn!("{msg}"));
    }

    fn error(&self, msg: String) {
        self.multi.suspend(|| tracing::error!("{msg}"));
    }
}

/// `Syncing: [=====>     ] 11704000 / 11704428 (4 blocks/sec, ETA: 1m 46s)`
pub fn progress_style(prefix: &str) -> Result<ProgressStyle> {
    ProgressStyle::with_template(&format!("{prefix}: [{{bar:40}}] {{pos}} / {{len}} ({{bps}}, ETA: {{eta}}) {{msg}}"))
        .map_err(|e| Error::Sync(format!("progress template: {e}")))
        .map(|s| {
            s.progress_chars("=> ").with_key("bps", |state: &ProgressState, w: &mut dyn std::fmt::Write| {
                let _ = write!(w, "{:.0} blocks/sec", state.per_sec());
            })
        })
}

/// Link-check and verify `blocks` on top of `tip`, then apply them in one sled transaction.
/// Pure blocking function so it can run on the blocking pool and be unit-tested.
pub fn apply_blocks(storage: &Storage, network: &Network, blocks: &[Block], mut tip: ChainTip, verify: bool) -> Result<ChainTip> {
    // cryptographic checks are independent per block → verify the whole batch across all cores first
    let crypto: Vec<Result<()>> = blocks
        .par_iter()
        .map(|block| {
            let height = block.height;
            let id = block.id.as_deref().ok_or_else(|| Error::Sync(format!("block {height} has no id")))?;
            if verify {
                let v = verify_block(block, network);
                if !v.verified {
                    return Err(Error::BlockValidation(format!("block {height} ({id}): {}", v.errors.join("; "))));
                }
            } else if height > 1 {
                let computed = block_id(block)?;
                if computed != id {
                    return Err(Error::BlockValidation(format!("block {height}: id {id} != computed {computed}")));
                }
            }
            Ok(())
        })
        .collect();
    for (i, block) in blocks.iter().enumerate() {
        let height = block.height;
        if height != tip.height + 1 {
            return Err(Error::Sync(format!("height gap: expected {}, got {height}", tip.height + 1)));
        }
        if let Some(early_ms) = crate::intake::future_slot_ms(block, network) {
            // less than a slot ahead and properly signed on top of the tip → held until the slot starts
            let held = crypto[i].is_ok()
                && tip.id.as_deref().is_none_or(|p| block.previous_block == p)
                && crate::intake::park_future(block, network, early_ms, verify);
            crate::intake::note_future_block(storage, block, early_ms, held);
            return Err(Error::FutureBlock(format!(
                "block {height} ({}) by {} takes slot {} which starts in {:.1}s — the forger's clock is ahead{}",
                block.id.as_deref().and_then(|i| i.get(..8)).unwrap_or("?"),
                block.generator_public_key,
                crate::delegate::round::slot_number(block.timestamp, network.milestone(height).blocktime),
                early_ms as f64 / 1000.0,
                if held { " (held until the slot starts)" } else { "" }
            )));
        }
        let id = block
            .id
            .clone()
            .ok_or_else(|| Error::Sync(format!("block {height} has no id")))?;
        if let Some(prev) = &tip.id {
            if &block.previous_block != prev {
                return Err(Error::BlockValidation(format!(
                    "block {height} ({id}) previousBlock {} does not match local tip {prev}",
                    block.previous_block
                )));
            }
        }
        tip = ChainTip { height, id: Some(id) };
    }
    for r in crypto {
        r?;
    }
    if verify {
        // another intake path moved the chain past the caller's tip: stateful checks would see these blocks' own effects
        let last = storage.get_last_height()?;
        if last != 0 && blocks.first().is_some_and(|b| b.height != last + 1) {
            return Err(Error::StaleTip(format!("block {} cannot be applied: chain tip is {last}", blocks[0].height)));
        }
        check_stateful_rules(storage, network, blocks)?;
    }
    storage.apply_blocks(blocks)?;
    Ok(tip)
}

/// Token state as seen inside a batch: storage + changes of already-checked transactions.
use std::collections::{BTreeMap, HashMap};

struct BatchTokenView<'a> {
    storage: &'a Storage,
    states: HashMap<String, crate::storage::TokenState>,
    balances: HashMap<(String, String), u64>,
    /// SHIP-43 orders touched inside the batch.
    orders: HashMap<String, crate::storage::TokenOrder>,
    /// Pending sObject registrations of the batch (sender → id → record); raw pointer because the map is mutated between calls.
    sobjects: *const HashMap<String, BTreeMap<String, crate::storage::SmartObject>>,
    /// SHIP-26 state touched inside the batch: collections, items (`None` = burned), items held per wallet.
    nft_collections: HashMap<String, crate::storage::NftCollection>,
    nft_items: HashMap<(String, u32), Option<crate::storage::NftItem>>,
    nft_counts: HashMap<String, u32>,
}

impl BatchTokenView<'_> {
    fn apply(&mut self, type_: u16, a: &crate::models::TokenAsset, sender: &str, height: u64, tx_id: &str) {
        use crate::models::token;
        // resolved before the balance closure borrows `self`
        let pending_order = a.order_id.as_deref().and_then(|oid| crate::rules::TokenView::order(self, oid));
        let mut bump = |addr: &str, delta: i128| {
            let e = self.balances.entry((addr.to_string(), a.id.clone())).or_insert_with(|| {
                self.storage.get_wallet(addr).ok().flatten().and_then(|w| w.tokens.get(&a.id).copied()).unwrap_or(0)
            });
            *e = (*e as i128 + delta).max(0) as u64;
        };
        match type_ {
            token::INIT => {
                let init = a.initial_supply.unwrap_or(0);
                bump(sender, init as i128);
                let symbol = crate::rules::TokenView::ticker_sobj(self, &a.id).map(|(_, n, _)| n).unwrap_or_default();
                self.states.insert(a.id.clone(), crate::storage::TokenState { symbol, decimals: a.decimals.unwrap_or(0), flags: a.flags.unwrap_or(0), supply: init, supply_cap: a.supply_cap.unwrap_or(0), owner: sender.to_string(), init_height: height, meta: None });
            }
            token::TRANSFER => {
                for it in a.transfers.as_deref().unwrap_or_default() {
                    bump(sender, -(it.amount as i128));
                    bump(&it.recipient_id, it.amount as i128);
                }
            }
            token::MINT => {
                let amount = a.amount.unwrap_or(0);
                bump(a.recipient_id.as_deref().unwrap_or(""), amount as i128);
                if let Some(st) = self.state_mut(&a.id) {
                    st.supply = st.supply.saturating_add(amount);
                }
            }
            token::META => {
                if let Some(st) = self.state_mut(&a.id) {
                    st.meta = a.meta.clone();
                }
            }
            token::SELL | token::SELL_V2 => {
                let amount = a.amount.unwrap_or(0);
                bump(sender, -(amount as i128));
                let unit = token::price_unit(type_, crate::rules::TokenView::token_state(self, &a.id).map_or(0, |s| s.decimals));
                self.orders.insert(tx_id.to_string(), crate::storage::TokenOrder { id: tx_id.to_string(), token_id: a.id.clone(), seller: sender.to_string(), amount, filled: 0, price: a.price.unwrap_or(0), unit, height, closed: None, fills: Vec::new() });
            }
            token::BUY | token::CANCEL => {
                let oid = a.order_id.clone().unwrap_or_default();
                let Some(mut o) = pending_order else { return };
                if type_ == token::BUY {
                    let amount = a.amount.unwrap_or(0);
                    bump(sender, amount as i128);
                    o.filled += amount;
                    if o.filled >= o.amount {
                        o.closed = Some(height);
                    }
                } else {
                    let seller = o.seller.clone();
                    bump(&seller, o.remaining() as i128);
                    o.closed = Some(height);
                }
                self.orders.insert(oid, o);
            }
            _ => {
                let amount = a.amount.unwrap_or(0);
                bump(sender, -(amount as i128));
                if let Some(st) = self.state_mut(&a.id) {
                    st.supply = st.supply.saturating_sub(amount);
                }
            }
        }
    }

    /// Effects of a checked typeGroup-4 transaction on the batch view.
    fn apply_nft(&mut self, type_: u16, a: &crate::models::NftAsset, sender: &str, height: u64) {
        use crate::models::nft;
        use crate::nft::NftView;
        let Some(mut c) = self.collection(&a.id) else { return };
        let bump = |view: &mut Self, addr: &str, delta: i64| {
            let cur = view.wallet_count(addr) as i64;
            view.nft_counts.insert(addr.to_string(), (cur + delta).max(0) as u32);
        };
        match type_ {
            nft::MINT => {
                let to = a.recipient_id.clone().unwrap_or_default();
                let count = a.count.unwrap_or(0) as u32;
                for serial in c.last_serial + 1..=c.last_serial + count {
                    self.nft_items.insert((a.id.clone(), serial), Some(crate::storage::NftItem { holder: to.clone(), minted: height, uri: a.uri.clone(), price: None }));
                }
                c.last_serial += count;
                c.live_count += count;
                bump(self, &to, count as i64);
            }
            nft::TRANSFER => {
                let serial = a.serial.unwrap_or(0);
                let to = a.recipient_id.clone().unwrap_or_default();
                if let Some(mut item) = self.item(&a.id, serial) {
                    item.holder = to.clone();
                    self.nft_items.insert((a.id.clone(), serial), Some(item));
                    bump(self, sender, -1);
                    bump(self, &to, 1);
                }
            }
            nft::SELL | nft::CANCEL | nft::BUY => {
                let serial = a.serial.unwrap_or(0);
                if let Some(mut item) = self.item(&a.id, serial) {
                    item.price = if type_ == nft::SELL { a.price } else { None };
                    if type_ == nft::BUY {
                        bump(self, &item.holder, -1);
                        bump(self, sender, 1);
                        item.holder = sender.to_string();
                    }
                    self.nft_items.insert((a.id.clone(), serial), Some(item));
                }
            }
            nft::BURN => {
                self.nft_items.insert((a.id.clone(), a.serial.unwrap_or(0)), None);
                c.live_count = c.live_count.saturating_sub(1);
                bump(self, sender, -1);
            }
            _ => {}
        }
        self.nft_collections.insert(a.id.clone(), c);
    }

    fn set_owner(&mut self, id: &str, owner: &str) {
        if let Some(st) = self.state_mut(id) {
            st.owner = owner.to_string();
        }
    }

    fn state_mut(&mut self, id: &str) -> Option<&mut crate::storage::TokenState> {
        if !self.states.contains_key(id) {
            let st = self.storage.token_state(id).ok().flatten()?;
            self.states.insert(id.to_string(), st);
        }
        self.states.get_mut(id)
    }
}

impl crate::nft::NftView for BatchTokenView<'_> {
    fn collection(&self, id: &str) -> Option<crate::storage::NftCollection> {
        self.nft_collections.get(id).cloned().or_else(|| self.storage.nft_collection(id).ok().flatten())
    }
    fn collection_owner(&self, id: &str) -> Option<String> {
        crate::rules::TokenView::token_owner(self, id)
    }
    fn item(&self, id: &str, serial: u32) -> Option<crate::storage::NftItem> {
        match self.nft_items.get(&(id.to_string(), serial)) {
            Some(i) => i.clone(),
            None => self.storage.nft_item(id, serial).ok().flatten(),
        }
    }
    fn wallet_count(&self, address: &str) -> u32 {
        self.nft_counts.get(address).copied().unwrap_or_else(|| self.storage.nft_wallet_count(address).unwrap_or(0))
    }
}

impl crate::rules::TokenView for BatchTokenView<'_> {
    fn token_owner(&self, id: &str) -> Option<String> {
        self.states.get(id).map(|s| s.owner.clone()).or_else(|| self.storage.token_owner(id).ok().flatten())
    }
    fn token_state(&self, id: &str) -> Option<crate::storage::TokenState> {
        self.states.get(id).cloned().or_else(|| self.storage.token_state(id).ok().flatten())
    }
    fn token_balance(&self, address: &str, id: &str) -> u64 {
        self.balances
            .get(&(address.to_string(), id.to_string()))
            .copied()
            .unwrap_or_else(|| self.storage.get_wallet(address).ok().flatten().and_then(|w| w.tokens.get(id).copied()).unwrap_or(0))
    }
    fn order(&self, id: &str) -> Option<crate::storage::TokenOrder> {
        self.orders.get(id).cloned().or_else(|| self.storage.token_order(id).ok().flatten())
    }
    fn open_orders(&self, seller: &str, token_id: &str) -> usize {
        let mut ids: std::collections::HashSet<String> = self.storage.wallet_orders(seller).unwrap_or_default().into_iter().filter(|o| o.token_id == token_id).map(|o| o.id).collect();
        for o in self.orders.values() {
            if o.seller == seller && o.token_id == token_id {
                if o.is_open() { ids.insert(o.id.clone()); } else { ids.remove(&o.id); }
            }
        }
        ids.len()
    }
    fn ticker_sobj(&self, id: &str) -> Option<(String, String, bool)> {
        // SAFETY: the pointer is refreshed before every use and the map outlives this view within check_stateful_rules.
        let pending = unsafe { &*self.sobjects };
        for (owner, recs) in pending {
            if let Some(r) = recs.get(id) {
                return (r.type_ == crate::models::token::TICKER_SOBJ_TYPE).then(|| (owner.clone(), r.data.name.clone().unwrap_or_default(), r.resigned));
            }
        }
        let (owner, r) = self.storage.get_sobject(id).ok().flatten()?;
        (r.type_ == crate::models::token::TICKER_SOBJ_TYPE).then(|| (owner, r.data.name.unwrap_or_default(), r.resigned))
    }
}

/// Sequential, wallet-aware rules over a batch (legacy `throwIfCannotBeApplied`): second signatures and
/// smart objects (sObjects). Effects of earlier transactions in the batch count for later ones.
pub fn check_stateful_rules(storage: &Storage, network: &Network, blocks: &[Block]) -> Result<()> {
    use crate::crypto::address_from_public_key;
    use std::collections::{BTreeMap, HashMap, HashSet};
    let mut keys: HashMap<String, Option<String>> = HashMap::new();
    let mut pq_keys: HashMap<String, Option<crate::crypto::pq::PqKey>> = HashMap::new();
    let pq_activation = network.pq_activation_height();
    let mut sobjects: HashMap<String, BTreeMap<String, crate::storage::SmartObject>> = HashMap::new();
    let mut names: HashSet<String> = HashSet::new();
    let mut transferred: HashMap<String, String> = HashMap::new();
    // STH moved inside this batch (address → delta): every debit / credit storage will apply, in legacy order
    // (transactions first, forger reward + fees after the block) → sender balance check like legacy `throwIfCannotBeApplied`
    let mut sth_delta: HashMap<String, i128> = HashMap::new();
    // HTLC locks opened inside the batch: lock id → (lock sender, recipient, amount)
    let mut pending_locks: HashMap<String, (String, String, u64)> = HashMap::new();
    let mut tokens = BatchTokenView { storage, states: HashMap::new(), balances: HashMap::new(), orders: HashMap::new(), sobjects: &sobjects as *const _, nft_collections: HashMap::new(), nft_items: HashMap::new(), nft_counts: HashMap::new() };
    for block in blocks {
        // SHIP-26: items minted in this block (consensus limit `nft.maxMintPerBlock`)
        let mut minted_in_block: u32 = 0;
        // stage C: the hybrid block signature is checked against the delegate's PQ key as of the state BEFORE this block
        if block.version == crate::models::BLOCK_VERSION_PQ {
            let generator = address_from_public_key(&block.generator_public_key, network.pubkey_hash)?;
            let key = match pq_keys.get(&generator) {
                Some(k) => k.clone(),
                None => storage.get_wallet(&generator)?.and_then(|w| w.pq_key),
            };
            let key = key.ok_or_else(|| Error::BlockValidation(format!("block {}: BlockPqKeyMissingError: delegate {} has no registered PQ key", block.height, block.generator_public_key)))?;
            if !crate::crypto::verify_block_pq_signature(block, &key.public_key)? {
                return Err(Error::BlockValidation(format!("block {}: BlockPqSignatureError: pqSignature does not verify against the delegate's PQ key", block.height)));
            }
        }
        for tx in &block.transactions {
            let sender = address_from_public_key(&tx.sender_public_key, network.pubkey_hash)?;
            let mut wallet = storage.get_wallet(&sender)?;
            if let Some(d) = sth_delta.get(&sender).copied().filter(|d| *d != 0) {
                // a wallet first funded inside this batch has no storage record yet
                let w = wallet.get_or_insert_with(|| crate::storage::WalletState::new(&sender));
                w.balance = (w.balance as i128 + d).clamp(i64::MIN as i128, i64::MAX as i128) as i64;
            }
            {
                use crate::models::{tx_type, TYPE_GROUP_CORE};
                let core = tx.type_group == TYPE_GROUP_CORE;
                let payments: i128 = tx.asset.as_ref().and_then(|a| a.payments.as_ref()).map(|p| p.iter().map(|x| x.amount as i128).sum()).unwrap_or(0);
                let spent = tx.amount as i128 + tx.fee as i128 + payments + crate::rules::token_buy_total(tx, &tokens) as i128;
                let available = wallet.as_ref().map(|w| w.balance as i128).unwrap_or(0);
                if block.height > 1 && available < spent {
                    let msg = format!("InsufficientBalanceError: sender {sender} has {available}, needs {spent}");
                    if network.milestone(block.height).strict_balance {
                        return Err(Error::BlockValidation(format!("block {} tx {}: {msg}", block.height, tx.id.as_deref().unwrap_or("?"))));
                    }
                    tracing::warn!(height = block.height, tx = tx.id.as_deref().unwrap_or("?"), %msg, "balance check would fail (milestone strictBalance is off)");
                }
                *sth_delta.entry(sender.clone()).or_default() -= spent;
                if core {
                    match tx.type_ {
                        tx_type::TRANSFER => {
                            if let Some(r) = &tx.recipient_id {
                                *sth_delta.entry(r.clone()).or_default() += tx.amount as i128;
                            }
                        }
                        tx_type::MULTI_PAYMENT => {
                            for p in tx.asset.as_ref().and_then(|a| a.payments.as_ref()).into_iter().flatten() {
                                *sth_delta.entry(p.recipient_id.clone()).or_default() += p.amount as i128;
                            }
                        }
                        tx_type::HTLC_LOCK => {
                            if let (Some(id), Some(r)) = (tx.id.clone(), tx.recipient_id.clone()) {
                                pending_locks.insert(id, (sender.clone(), r, tx.amount));
                            }
                        }
                        tx_type::HTLC_CLAIM | tx_type::HTLC_REFUND => {
                            let lock_id = tx.asset.as_ref().and_then(|a| a.claim.as_ref().map(|c| c.lock_transaction_id.clone()).or_else(|| a.refund.as_ref().map(|r| r.lock_transaction_id.clone())));
                            let lock = lock_id.as_deref().and_then(|id| {
                                pending_locks.remove(id).or_else(|| {
                                    let l = storage.get_lock(id).ok().flatten()?;
                                    let from = address_from_public_key(&l.sender_public_key, network.pubkey_hash).ok()?;
                                    Some((from, l.recipient_id, l.amount))
                                })
                            });
                            if let Some((from, to, amount)) = lock {
                                let credited = if tx.type_ == tx_type::HTLC_CLAIM { to } else { from };
                                *sth_delta.entry(credited).or_default() += amount as i128;
                            }
                        }
                        _ => {}
                    }
                }
            }
            if !keys.contains_key(&sender) {
                keys.insert(sender.clone(), wallet.as_ref().and_then(|w| w.second_public_key.clone()));
                pq_keys.insert(sender.clone(), wallet.as_ref().and_then(|w| w.pq_key.clone()));
            }
            let fail = |e: String| {
                Error::BlockValidation(format!("block {} tx {}: {e}", block.height, tx.id.as_deref().unwrap_or("?")))
            };
            let view = crate::rules::PqWalletView {
                second_public_key: keys[&sender].as_deref(),
                pq_key: pq_keys[&sender].as_ref(),
                commitment: wallet.as_ref().and_then(|w| w.pq_commitment.as_ref()),
            };
            if let Some(k) = crate::rules::check_pq(tx, network.milestone(block.height), block.height, pq_activation, view).map_err(fail)? {
                pq_keys.insert(sender.clone(), Some(k));
                keys.insert(sender.clone(), None);
            }
            crate::rules::check_second_signature(tx, keys[&sender].as_deref()).map_err(fail)?;
            if let Some(pk) = crate::rules::registered_second_key(tx).map_err(fail)? {
                keys.insert(sender.clone(), Some(pk.to_string()));
            }
            if tx.is_token() {
                if !storage.network().milestone(block.height).tokens {
                    return Err(fail("Token transaction before tokens activation".into()));
                }
                let a = crate::rules::check_token_format(tx, storage.network().milestone(block.height)).map_err(fail)?;
                tokens.sobjects = &sobjects as *const _;
                crate::rules::check_token(tx, &a, &sender, &tokens).map_err(fail)?;
                crate::rules::check_token_reserved(tx, &a, &sender, &tokens, storage.network().milestone(block.height)).map_err(fail)?;
                if tx.type_ == crate::models::token::BUY {
                    // STH leg of a fill: buyer → seller, on top of the fee already subtracted above.
                    // Always strict (unlike legacy core transfers): tokens must never be bought with coins the buyer lacks.
                    let total = crate::rules::token_buy_total(tx, &tokens) as i128;
                    let have = wallet.as_ref().map(|w| w.balance as i128).unwrap_or(0);
                    if have < total + tx.fee as i128 {
                        return Err(fail(format!("TokenBuyInsufficientBalanceError: buyer has {have}, needs {}", total + tx.fee as i128)));
                    }
                    let seller = crate::rules::TokenView::order(&tokens, a.order_id.as_deref().unwrap_or_default()).map(|o| o.seller).unwrap_or_default();
                    *sth_delta.entry(sender.clone()).or_default() -= total;
                    *sth_delta.entry(seller).or_default() += total;
                }
                tokens.apply(tx.type_, &a, &sender, block.height, tx.id.as_deref().unwrap_or_default());
                if tx.type_ == crate::models::token::INIT && a.flags.unwrap_or(0) & crate::models::token::FLAG_NFT != 0 {
                    tokens.nft_collections.insert(a.id.clone(), crate::storage::NftCollection { cap: a.supply_cap.unwrap_or(0) as u32, royalty_bps: a.royalty_bps.unwrap_or(0), last_serial: 0, live_count: 0, init_height: block.height, listed: 0 });
                }
                continue;
            }
            if tx.type_group == crate::models::TYPE_GROUP_NFT {
                let ms = storage.network().milestone(block.height);
                let a = crate::nft::check_nft_format(tx, ms).map_err(fail)?;
                tokens.sobjects = &sobjects as *const _;
                crate::nft::check_nft(tx, &a, &sender, &tokens, ms).map_err(fail)?;
                if tx.type_ == crate::models::nft::MINT {
                    minted_in_block += a.count.unwrap_or(0) as u32;
                    if minted_in_block > ms.nft.max_mint_per_block {
                        return Err(fail(format!("block_mint_limit: more than {} items minted in one block", ms.nft.max_mint_per_block)));
                    }
                }
                if tx.type_ == crate::models::nft::BUY {
                    // STH legs of a purchase, on top of the fee: buyer → seller, royalty → current ticker owner. Always strict.
                    use crate::nft::NftView;
                    let price = a.price.unwrap_or(0);
                    let have = wallet.as_ref().map(|w| w.balance as i128).unwrap_or(0);
                    if have < price as i128 + tx.fee as i128 {
                        return Err(fail(format!("nft_insufficient_balance: buyer has {have}, needs {}", price as i128 + tx.fee as i128)));
                    }
                    let seller = tokens.item(&a.id, a.serial.unwrap_or(0)).map(|i| i.holder).unwrap_or_default();
                    let owner = tokens.collection_owner(&a.id);
                    let bps = tokens.collection(&a.id).map_or(0, |c| c.royalty_bps);
                    let royalty = crate::nft::royalty(price, bps, &seller, owner.as_deref());
                    *sth_delta.entry(sender.clone()).or_default() -= price as i128;
                    *sth_delta.entry(seller).or_default() += (price - royalty) as i128;
                    if let (Some(owner), true) = (owner, royalty > 0) {
                        *sth_delta.entry(owner).or_default() += royalty as i128;
                    }
                }
                tokens.apply_nft(tx.type_, &a, &sender, block.height);
                continue;
            }
            if tx.is_sobj() {
                let e = tx.sobj_asset().unwrap_or_default();
                // an sObject handed over earlier in the batch no longer answers to the old owner (storage still shows it there)
                if let Some(reg) = e.registration_id.as_deref().filter(|_| e.action != crate::models::sobj::ACTION_BUY) {
                    if transferred.get(reg).is_some_and(|owner| *owner != sender) {
                        return Err(fail("SmartObjectNotRegisteredError".into()));
                    }
                }
                let taken = |name: &str, t: u8| {
                    names.contains(&format!("{}-{t}", name.to_lowercase()))
                        || storage.sobj_by_name(name, t).ok().flatten().is_some()
                };
                // batch-aware global lookup (pending maps first, then storage)
                let lookup = |reg: &str| {
                    sobjects
                        .iter()
                        .find_map(|(owner, recs)| recs.get(reg).map(|r| (owner.clone(), r.clone())))
                        .or_else(|| storage.get_sobject(reg).ok().flatten())
                };
                let empty = BTreeMap::new();
                let pending_ref = sobjects.get(&sender).unwrap_or(&empty);
                let supply = |id: &str| crate::rules::TokenView::token_state(&tokens, id).map(|s| s.supply);
                let nft_live = |id: &str| crate::nft::NftView::collection(&tokens, id).map_or(0, |c| c.live_count);
                crate::rules::check_sobj(tx, storage.network().milestone(block.height), wallet.as_ref(), pending_ref, taken, &lookup, supply, nft_live).map_err(fail)?;
                let buy = e.action == crate::models::sobj::ACTION_BUY;
                if buy || e.action == crate::models::sobj::ACTION_TRANSFER {
                    let reg = e.registration_id.clone().unwrap_or_default();
                    let (from, to) = if buy {
                        let (owner, rec) = lookup(&reg).ok_or_else(|| fail("SmartObjectNotRegisteredError".into()))?;
                        let price = rec.price.unwrap_or(0) as i128;
                        *sth_delta.entry(sender.clone()).or_default() -= price;
                        *sth_delta.entry(owner.clone()).or_default() += price;
                        (owner, sender.clone())
                    } else {
                        (sender.clone(), e.recipient_id.clone().unwrap_or_default())
                    };
                    let mut rec = sobjects
                        .get_mut(&from)
                        .and_then(|m| m.remove(&reg))
                        .or_else(|| storage.get_wallet(&from).ok().flatten().and_then(|w| w.sobjects.get(&reg).cloned()))
                        .ok_or_else(|| fail("SmartObjectNotRegisteredError".into()))?;
                    rec.price = None;
                    sobjects.entry(to.clone()).or_default().insert(reg.clone(), rec);
                    tokens.set_owner(&reg, &to);
                    transferred.insert(reg, to);
                    continue;
                }
                let pending = sobjects.entry(sender.clone()).or_default();
                match e.action {
                    crate::models::sobj::ACTION_REGISTER => {
                        let name = e.data.name.clone().unwrap_or_default();
                        names.insert(format!("{}-{}", name.to_lowercase(), e.type_));
                        pending.insert(
                            tx.id.clone().unwrap_or_default(),
                            crate::storage::SmartObject { type_: e.type_, sub_type: e.sub_type, data: e.data, resigned: false, price: None },
                        );
                    }
                    action => {
                        let reg = e.registration_id.unwrap_or_default();
                        let mut rec = pending
                            .get(&reg)
                            .cloned()
                            .or_else(|| wallet.as_ref().and_then(|w| w.sobjects.get(&reg).cloned()))
                            .ok_or_else(|| fail("SmartObjectNotRegisteredError".into()))?;
                        match action {
                            crate::models::sobj::ACTION_UPDATE => rec.data.ntfry_data = e.data.ntfry_data,
                            crate::models::sobj::ACTION_SELL => rec.price = e.price.filter(|p| *p > 0),
                            _ => rec.resigned = true,
                        }
                        pending.insert(reg, rec);
                    }
                }
            }
        }
        // forger gets reward + fees after the block's transactions (legacy order)
        if let Ok(generator) = address_from_public_key(&block.generator_public_key, network.pubkey_hash) {
            let ms = network.milestone(block.height);
            let inits = block.transactions.iter().filter(|t| t.type_group == crate::models::TYPE_GROUP_TOKEN && t.type_ == crate::models::token::INIT).count() as u64;
            let burned = if network.burn_address.is_empty() { 0 } else { inits * ms.token_fees.init_burn() };
            *sth_delta.entry(generator).or_default() += block.reward as i128 + block.total_fee as i128 - burned as i128;
        }
    }
    Ok(())
}
