//! Author: TechnoL0g
//!
//! Block intake over the legacy P2P port: parallel catch-up (400-block ranges pulled from the
//! N best peers concurrently, applied strictly in order) followed by a live follow loop.

use super::{PeerTable, LegacyPeer, MAX_BLOCKS_PER_REQUEST};
use crate::error::{Error, Result};
use crate::models::Block;
use crate::storage::Storage;
use crate::delegate::forger::group;
use crate::sync::{apply_blocks, progress_style, ChainTip};
use indicatif::ProgressBar;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Gap between two `getBlocks` to the same legacy peer, measured from the previous reply: legacy nodes
/// rate-limit `p2p.blocks.getBlocks` per IP and reset connections that arrive too soon after a reply.
const MIN_ROUND: Duration = Duration::from_millis(1_500);
/// Health probes are short: an unreachable peer must not stall the table refresh.
const PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const PROBE_CONCURRENCY: usize = 16;
/// The followed peer must be this many blocks behind the best peer in the table before we call it lagging.
const LAG_BLOCKS: u64 = 2;
/// How long a lagging block source is parked so `best_for_blocks` picks somebody else.
const LAG_PARK: Duration = Duration::from_secs(60);

/// The followed peer reports no new blocks while the rest of the table is `LAG_BLOCKS`+ ahead of our tip for longer
/// than one slot → switch peer. `lag_since` is the moment the lag was first seen (reset when it clears).
fn lagging_peer(peer_height: u64, tip: u64, best_height: u64, blocktime: u64, now: Instant, lag_since: &mut Option<Instant>) -> bool {
    if peer_height > tip || best_height < tip + LAG_BLOCKS {
        *lag_since = None;
        return false;
    }
    let since = *lag_since.get_or_insert(now);
    now.duration_since(since).as_secs() >= blocktime.max(1)
}

#[derive(Clone)]
pub struct P2pOptions {
    /// Full cryptographic verification of every block.
    pub verify: bool,
    /// Peers pulled from concurrently during catch-up.
    pub parallel: usize,
    /// Hide the progress bar.
    pub quiet: bool,
    /// How often the peer table is re-probed.
    pub refresh_interval: Duration,
    pub timeout: Duration,
    /// iroh layer: its peers join the download scheduler next to the legacy IPs.
    pub iroh: Option<Arc<crate::p2p_iroh::IrohNode>>,
}

impl Default for P2pOptions {
    fn default() -> Self {
        Self { verify: true, parallel: 4, quiet: false, refresh_interval: Duration::from_secs(60), timeout: Duration::from_secs(20), iroh: None }
    }
}

impl std::fmt::Debug for P2pOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("P2pOptions").field("verify", &self.verify).field("parallel", &self.parallel).field("iroh", &self.iroh.is_some()).finish()
    }
}

/// Where a block range is pulled from.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Source {
    /// Legacy peer IP; the port is the network's `p2p.legacy_port` (4001 mainnet, 4002 newnet) — see `Legacy` display below.
    Legacy(String),
    Iroh(iroh::EndpointId),
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Source::Legacy(ip) => write!(f, "legacy:{ip}"),
            Source::Iroh(id) => write!(f, "iroh:{}", id.fmt_short()),
        }
    }
}

/// Fetch one range over iroh RPC.
async fn fetch_range_iroh(node: &crate::p2p_iroh::IrohNode, id: iroh::EndpointId, from: u64, limit: u32) -> Option<Vec<Block>> {
    match tokio::time::timeout(Duration::from_secs(30), crate::p2p_iroh::fetch_blocks(&node.endpoint, &node.peers, id, from, limit)).await {
        Ok(Ok(blocks)) => Some(blocks),
        Ok(Err(e)) => {
            tracing::debug!(peer = %id.fmt_short(), from, error = %e, "iroh GetBlocks failed");
            None
        }
        Err(_) => {
            node.peers.record_rpc(id, None, None);
            None
        }
    }
}

fn tip_of(storage: &Storage) -> Result<ChainTip> {
    Ok(match storage.get_last_block()? {
        Some(b) => ChainTip { height: b.height, id: b.id },
        None => ChainTip { height: 0, id: None },
    })
}

/// Fetch one range from a peer (fresh connection: legacy peers reset the socket after a large reply).
pub(crate) async fn fetch_range(table: &PeerTable, ip: &str, from: u64, limit: u32, timeout: Duration) -> std::result::Result<Vec<Block>, String> {
    let started = Instant::now();
    let result = async {
        let mut peer = LegacyPeer::connect(ip, table.port(), timeout).await?;
        peer.get_blocks(from, limit).await
    }
    .await;
    match result {
        Ok(blocks) if !blocks.is_empty() => {
            let reached = blocks.last().map(|b| b.height);
            tracing::debug!(peer = ip, from, asked = limit, got = blocks.len(), ms = started.elapsed().as_millis() as u64, "getBlocks ok");
            table.record_blocks_success(ip, started.elapsed(), blocks.len(), reached);
            Ok(blocks)
        }
        Ok(_) => {
            tracing::debug!(peer = ip, from, "getBlocks returned nothing");
            table.record_blocks_failure(ip);
            Err("empty reply".into())
        }
        Err(e) => {
            tracing::debug!(peer = ip, from, error = %e, "getBlocks failed");
            table.record_blocks_failure(ip);
            Err(e.to_string())
        }
    }
}

async fn apply(storage: &Arc<Storage>, blocks: Vec<Block>, tip: ChainTip, verify: bool) -> Result<ChainTip> {
    let st = storage.clone();
    let net = storage.network().clone();
    tokio::task::spawn_blocking(move || apply_blocks(&st, &net, &blocks, tip, verify))
        .await
        .map_err(|e| Error::Sync(format!("apply task failed: {e}")))?
}

/// Pull the blocks between our tip and `target` from one legacy peer that claims to have them (a `postBlock` for
/// tip+2, a getStatus one block ahead during the forging quorum) and apply them. Bounded to one small request.
pub async fn pull_gap_from(storage: &Arc<Storage>, table: &PeerTable, ip: &str, target: u64, verify: bool) -> Result<ChainTip> {
    let tip = tip_of(storage)?;
    if target <= tip.height {
        return Ok(tip);
    }
    let want = (target - tip.height).min(MAX_BLOCKS_PER_REQUEST as u64) as u32;
    let blocks = fetch_range(table, ip, tip.height, want, Duration::from_secs(2)).await.map_err(Error::Sync)?;
    let got = blocks.len();
    let new_tip = apply(storage, blocks, tip, verify).await?;
    tracing::info!(peer = ip, blocks = got, height = new_tip.height, "gap filled from legacy peer");
    Ok(new_tip)
}


/// Range scheduler shared by the download workers: next range to fetch, ranges to retry,
/// per-peer request spacing and the set of peers currently busy.
#[derive(Default)]
struct Scheduler {
    next_from: u64,
    target: u64,
    window_end: u64,
    /// `(from, to)` ranges to re-fetch (partial replies leave their tail here).
    retry: std::collections::BTreeSet<(u64, u64)>,
    busy: std::collections::HashSet<Source>,
    last_request: std::collections::HashMap<Source, Instant>,
    done: bool,
}

struct Fetched {
    from: u64,
    to: u64,
    source: Source,
    blocks: Option<Vec<Block>>,
    error: Option<String>,
}

/// Candidate sources for a range ending at `need_height`: iroh peers that have it (fastest first),
/// then the legacy peers with the best measured `getBlocks` speed.
fn candidates(table: &PeerTable, iroh: Option<&crate::p2p_iroh::IrohNode>, need_height: u64) -> Vec<Source> {
    let mut out: Vec<Source> = Vec::new();
    if let Some(node) = iroh {
        // light peers only when they still hold the range start
        let from = need_height.saturating_sub(super::MAX_BLOCKS_PER_REQUEST as u64);
        let mut peers: Vec<_> = node.peers.snapshot().into_iter().filter(|p| p.height >= need_height && p.failures < 3 && p.has_history_from(from)).collect();
        peers.sort_by_key(|p| (p.pruned_below > 0, p.latency_ms.unwrap_or(u64::MAX)));
        out.extend(peers.into_iter().map(|p| Source::Iroh(p.id)));
    }
    out.extend(table.best_for_blocks_from(8, need_height.saturating_sub(super::MAX_BLOCKS_PER_REQUEST as u64)).into_iter().map(Source::Legacy));
    out
}

/// One download worker: repeatedly takes the next range (retries first) and the best idle peer.
async fn worker(
    table: Arc<PeerTable>,
    iroh: Option<Arc<crate::p2p_iroh::IrohNode>>,
    sched: Arc<std::sync::Mutex<Scheduler>>,
    out: tokio::sync::mpsc::Sender<Fetched>,
    timeout: Duration,
) {
    loop {
        let job = {
            let mut s = sched.lock().unwrap_or_else(|e| e.into_inner());
            if s.done {
                return;
            }
            let range = s.retry.pop_first().or_else(|| {
                (s.next_from < s.target && s.next_from < s.window_end).then(|| {
                    let f = s.next_from;
                    let to = (f + MAX_BLOCKS_PER_REQUEST as u64).min(s.target);
                    s.next_from = to;
                    (f, to)
                })
            });
            match range {
                None => None,
                Some((from, to)) => {
                    let now = Instant::now();
                    let source = candidates(&table, iroh.as_deref(), to).into_iter().find(|src| {
                        // legacy peers allow one getBlocks per second; iroh peers have no such limit
                        !s.busy.contains(src)
                            && (matches!(src, Source::Iroh(_)) || s.last_request.get(src).map_or(true, |t| now.duration_since(*t) >= MIN_ROUND))
                    });
                    match source {
                        Some(src) => {
                            // unknown legacy peers get a small probe request; proven ones as much as fits the time budget
                            let cap = match &src {
                                Source::Legacy(ip) => table.blocks_limit(ip),
                                Source::Iroh(_) => MAX_BLOCKS_PER_REQUEST,
                            };
                            let limit = (to - from).min(cap as u64) as u32;
                            s.busy.insert(src.clone());
                            s.last_request.insert(src.clone(), now);
                            Some((from, to, limit, src))
                        }
                        None => {
                            // no idle peer right now: put the range back and wait a little
                            s.retry.insert((from, to));
                            None
                        }
                    }
                }
            }
        };
        let Some((from, to, limit, source)) = job else {
            tokio::time::sleep(Duration::from_millis(150)).await;
            continue;
        };
        let (blocks, error) = match (&source, &iroh) {
            (Source::Legacy(ip), _) => match fetch_range(&table, ip, from, limit, timeout).await {
                Ok(b) => (Some(b), None),
                Err(e) => (None, Some(e)),
            },
            (Source::Iroh(id), Some(node)) => (fetch_range_iroh(node, *id, from, limit).await, None),
            (Source::Iroh(_), None) => (None, None),
        };
        {
            let mut s = sched.lock().unwrap_or_else(|e| e.into_inner());
            s.busy.remove(&source);
            // legacy nodes drop the socket after a getBlocks reply and refuse the same IP for a moment: space from the reply
            s.last_request.insert(source.clone(), Instant::now());
        }
        if out.send(Fetched { from, to, source, blocks, error }).await.is_err() {
            return;
        }
    }
}

/// Pull blocks until the local tip reaches the best height known to the peer table.
/// `parallel` workers keep ranges in flight independently (a slow peer never stalls the others);
/// results are applied strictly in height order, failed or invalid ranges are re-queued.
pub async fn catch_up(storage: Arc<Storage>, table: Arc<PeerTable>, opts: &P2pOptions) -> Result<u64> {
    {
        let st = storage.clone();
        tokio::task::spawn_blocking(move || crate::genesis::ensure_genesis(&st, st.network()))
            .await
            .map_err(|e| Error::Sync(format!("genesis task failed: {e}")))??;
    }
    let mut tip = tip_of(&storage)?;
    let best_known = |table: &PeerTable| table.best_height().max(opts.iroh.as_ref().map(|n| n.peers.best_height()).unwrap_or(0));
    let target = best_known(&table);
    if target <= tip.height {
        return Ok(0);
    }
    let parallel = opts.parallel.max(1);
    let window = (parallel as u64 * 3) * MAX_BLOCKS_PER_REQUEST as u64;
    tracing::info!(from = tip.height, to = target, parallel, "catching up over legacy P2P");
    let pb = if opts.quiet { ProgressBar::hidden() } else { ProgressBar::new(target) };
    pb.set_style(progress_style("Syncing")?);
    pb.set_position(tip.height);
    let started = Instant::now();
    let mut applied = 0u64;
    let mut last_log = Instant::now();

    let sched = Arc::new(std::sync::Mutex::new(Scheduler {
        next_from: tip.height,
        target,
        window_end: tip.height + window,
        ..Default::default()
    }));
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Fetched>(parallel * 2);
    let workers: Vec<_> = (0..parallel)
        .map(|_| tokio::spawn(worker(table.clone(), opts.iroh.clone(), sched.clone(), tx.clone(), opts.timeout)))
        .collect();
    drop(tx);

    let mut pending: std::collections::BTreeMap<u64, (Source, Vec<Block>)> = Default::default();
    let punish = |src: &Source| match src {
        Source::Legacy(ip) => table.record_blocks_failure(ip),
        Source::Iroh(id) => {
            if let Some(n) = &opts.iroh {
                n.peers.record_rpc(*id, None, None);
            }
        }
    };
    // near the tip keep undo records so a fork (e.g. blocks forged while isolated) can be rolled back
    storage.set_undo_enabled(target - tip.height <= 2 * crate::storage::UNDO_DEPTH);
    let mut fork_depth = 1u64;
    let mut failures_in_row = 0u32;
    // who gave us each recent block: when a peer proves our tip is off-branch, the supplier of that tip is serving the
    // orphaned branch (typically a sibling PQ Node) and must stop being a block source, or the two keep re-feeding it
    let mut supplier: std::collections::BTreeMap<u64, Source> = Default::default();
    let mut last_fork_height = 0u64;
    let result: Result<()> = async {
        loop {
            // apply everything contiguous with the tip
            while let Some((source, blocks)) = pending.remove(&tip.height) {
                let from = tip.height;
                let forked = blocks[0].height == tip.height + 1 && tip.id.as_deref().is_some_and(|id| blocks[0].previous_block != id);
                if forked {
                    // every peer serves another branch on top of our tip: our last blocks are orphaned
                    let target = tip.height.saturating_sub(fork_depth).max(1);
                    if let Some(bad) = supplier.get(&tip.height) {
                        if *bad != source {
                            tracing::warn!(peer = %bad, height = tip.height, "peer served the orphaned branch, parking it as a block source");
                            punish(bad);
                        }
                    }
                    last_fork_height = tip.height;
                    let st = storage.clone();
                    let rolled = tokio::task::spawn_blocking(move || st.rollback_to(target)).await.map_err(|e| Error::Sync(e.to_string()))?;
                    match rolled {
                        Ok(h) => tracing::warn!(peer = %source, from = tip.height, to = h, their_previous = blocks[0].previous_block.get(..16).unwrap_or(""), "fork detected during catch-up, rolled back"),
                        Err(e) => {
                            tracing::error!(error = %e, height = tip.height, "rollback failed or refused (FinalityViolation = SHIP-35 hard mode protects a final block; otherwise undo records missing — delete the database and resync from snapshot)");
                            tokio::time::sleep(Duration::from_secs(10)).await;
                        }
                    }
                    fork_depth = (fork_depth * 3).min(crate::storage::UNDO_DEPTH);
                    tip = tip_of(&storage)?;
                    pb.set_position(tip.height);
                    pending.clear();
                    let mut s = sched.lock().unwrap_or_else(|e| e.into_inner());
                    s.retry.clear();
                    s.next_from = tip.height;
                    continue;
                }
                match apply(&storage, blocks, tip.clone(), opts.verify).await {
                    Ok(new_tip) => {
                        for h in tip.height + 1..=new_tip.height {
                            supplier.insert(h, source.clone());
                        }
                        supplier.retain(|h, _| *h + 2 * crate::storage::UNDO_DEPTH > new_tip.height);
                        applied += new_tip.height - tip.height;
                        tip = new_tip;
                        pb.set_position(tip.height);
                        failures_in_row = 0;
                        // a branch that just got rolled back may be re-fed by another peer: keep the depth until we are clearly past it
                        if tip.height > last_fork_height + 10 {
                            fork_depth = 1;
                        }
                    }
                    Err(Error::StaleTip(msg)) => {
                        // another intake path (gossip / postBlock) applied these heights meanwhile — not the peer's fault
                        tracing::debug!(peer = %source, from, %msg, "range already applied by another path, resyncing tip");
                        tip = tip_of(&storage)?;
                        pb.set_position(tip.height);
                        pending.retain(|h, _| *h >= tip.height);
                    }
                    Err(e) => {
                        tracing::warn!(peer = %source, from, error = %e, "peer blocks rejected, re-requesting range");
                        punish(&source);
                        pending.clear();
                        let mut s = sched.lock().unwrap_or_else(|e| e.into_inner());
                        s.retry.clear();
                        s.next_from = from;
                    }
                }
            }
            let current_target = best_known(&table);
            let finished = {
                let mut s = sched.lock().unwrap_or_else(|e| e.into_inner());
                s.target = s.target.max(current_target);
                s.window_end = tip.height + window;
                pb.set_length(s.target);
                tip.height >= s.target
            };
            if finished {
                break Ok(());
            }
            if opts.quiet && last_log.elapsed() >= Duration::from_secs(30) {
                let rate = applied as f64 / started.elapsed().as_secs_f64().max(0.001);
                tracing::info!(height = tip.height, target = current_target, rate = format!("{rate:.0} blocks/sec"), "catch-up progress");
                last_log = Instant::now();
            }
            let Some(f) = rx.recv().await else { break Err(Error::Sync("download workers stopped".into())) };
            match f.blocks {
                Some(b) if !b.is_empty() && b[0].height == f.from + 1 => {
                    failures_in_row = 0;
                    let last = b[b.len() - 1].height;
                    if f.from >= tip.height {
                        pending.insert(f.from, (f.source, b));
                    }
                    if last < f.to && last >= tip.height {
                        // probe-sized / short reply: the tail of the range goes back to the queue
                        sched.lock().unwrap_or_else(|e| e.into_inner()).retry.insert((last, f.to));
                    }
                }
                _ => {
                    failures_in_row += 1;
                    // with a handful of peers every failure matters — say why (large networks: debug + re-probe warning)
                    let few_peers = table.len() <= 3;
                    let error = f.error.as_deref().unwrap_or(if f.blocks.is_some() { "reply did not start at the requested height" } else { "no reply" });
                    if few_peers {
                        tracing::warn!(peer = %f.source, from = f.from, to = f.to, error, "getBlocks failed");
                    } else {
                        tracing::debug!(peer = %f.source, from = f.from, to = f.to, error, "getBlocks failed");
                    }
                    if f.from >= tip.height {
                        sched.lock().unwrap_or_else(|e| e.into_inner()).retry.insert((f.from, f.to));
                    }
                    if failures_in_row >= parallel as u32 * 3 {
                        tracing::warn!("legacy peers keep failing, re-probing the peer table");
                        table.refresh(PROBE_CONCURRENCY, PROBE_TIMEOUT).await;
                        failures_in_row = 0;
                    }
                }
            }
        }
    }
    .await;
    sched.lock().unwrap_or_else(|e| e.into_inner()).done = true;
    drop(rx);
    for w in workers {
        w.abort();
    }
    pb.finish_and_clear();
    result?;
    let secs = started.elapsed().as_secs_f64().max(0.001);
    tracing::info!(height = tip.height, applied, rate = format!("{:.0} blocks/sec", applied as f64 / secs), "catch-up complete");
    Ok(applied)
}

/// Steady state: poll the best peer every blocktime, apply new blocks. Returns `Ok(())` when the
/// node fell more than two ranges behind (caller re-runs `catch_up`).
async fn follow_live(storage: &Arc<Storage>, table: &PeerTable, opts: &P2pOptions) -> Result<()> {
    let network = storage.network().clone();
    // near the tip every block is applied on its own with an undo record → forks can be rolled back
    storage.set_undo_enabled(true);
    let mut fork_depth = 1u64;
    let mut last_ip = String::new();
    let mut last_warn: Option<Instant> = None;
    loop {
        let Some(ip) = table.best_for_blocks(1).into_iter().next() else {
            // every alive peer parked as a block source (our own gossip/pull races count as failures) → forgive them
            let unparked = table.unpark_blocks();
            if unparked > 0 {
                tracing::warn!(unparked, "all legacy peers were parked as block sources, parking lifted");
                continue;
            }
            // a private network without p2p.legacy_peers has nobody to probe: say it once, then stay quiet
            let empty = table.is_empty();
            if last_warn.is_none_or(|t| t.elapsed() >= Duration::from_secs(300)) {
                if empty {
                    tracing::info!("no legacy peers configured (p2p.legacy_peers empty) — legacy follow idle, blocks come from this node's forging / iroh");
                } else {
                    tracing::warn!("no healthy legacy peers, re-probing every 5s");
                }
                last_warn = Some(Instant::now());
            }
            tokio::time::sleep(Duration::from_secs(if empty { 30 } else { 5 })).await;
            table.refresh(PROBE_CONCURRENCY, PROBE_TIMEOUT).await;
            continue;
        };
        let started = Instant::now();
        let mut peer = match LegacyPeer::connect(&ip, table.port(), opts.timeout).await {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(peer = ip, error = %e, "legacy peer unreachable");
                table.record_failure(&ip);
                continue;
            }
        };
        if ip != last_ip {
            tracing::info!(peer = ip, port = table.port(), "following chain via legacy peer");
            last_ip = ip.clone();
        }
        // legacy nodes drop the socket right after a getBlocks reply → the next call fails by design
        let mut just_fetched = false;
        let mut lag_since = None::<Instant>;
        loop {
            let tip = tip_of(storage)?;
            let status = match peer.get_status().await {
                Ok(s) => s,
                Err(e) if just_fetched || e.to_string().contains("Connection reset") => {
                    // legacy nodes reset the socket after a getBlocks reply and refuse the same IP for ~1 s
                    tracing::debug!(peer = ip, error = %e, "socket reset after getBlocks (expected), reconnecting");
                    tokio::time::sleep(MIN_ROUND).await;
                    break;
                }
                Err(e) => {
                    tracing::warn!(peer = ip, error = %e, "getStatus failed, switching peer");
                    table.record_failure(&ip);
                    break;
                }
            };
            just_fetched = false;
            let peer_height = status.state.as_ref().map(|s| s.height as u64).unwrap_or(0);
            table.record_success(&ip, started.elapsed(), Some(peer_height));
            let best = table.best_height();
            let blocktime = u64::from(network.milestone(tip.height.max(1)).blocktime);
            if lagging_peer(peer_height, tip.height, best, blocktime, Instant::now(), &mut lag_since) {
                // the peer we follow is itself stuck (or is another stalled PQ Node) while the network moved on
                tracing::warn!(peer = ip, peer_height = group(peer_height), tip = group(tip.height), network = group(best), "followed peer lags behind the network, switching block source");
                crate::intake::note_stall_reason("lagging-peer", &ip, format!("followed peer {ip} stuck at {} while the network is at {} — switched block source", group(peer_height), group(best)), tip.height);
                table.park_blocks_for(&ip, LAG_PARK);
                break;
            }
            if peer_height <= tip.height {
                // poll fast: a forging node must see the previous slot's block within a second or two
                tokio::time::sleep(Duration::from_millis(1_200)).await;
                continue;
            }
            if peer_height - tip.height > 2 * MAX_BLOCKS_PER_REQUEST as u64 {
                return Ok(());
            }
            let blocks = match peer.get_blocks(tip.height, MAX_BLOCKS_PER_REQUEST).await {
                Ok(b) => b,
                Err(e) => {
                    // Legacy nodes often reset the socket right after a large getBlocks reply; just reconnect.
                    tracing::debug!(peer = ip, error = %e, "getBlocks connection dropped, reconnecting");
                    break;
                }
            };
            if blocks.is_empty() {
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
            let (from, to) = (blocks[0].height, blocks[blocks.len() - 1].height);
            let current = tip_of(storage)?;
            if current.height != tip.height {
                // gossip / postBlock moved the tip while we were downloading: these blocks are (partly) known already
                tracing::debug!(peer = ip, asked_from = tip.height, tip = current.height, "tip moved during getBlocks, re-polling");
                just_fetched = true;
                continue;
            }
            let forked = blocks[0].height == tip.height + 1 && tip.id.as_deref().is_some_and(|id| blocks[0].previous_block != id);
            if forked {
                // the network continued on another branch: roll back and resync from the best peer
                let target = tip.height.saturating_sub(fork_depth).max(1);
                let st = storage.clone();
                let rolled = tokio::task::spawn_blocking(move || st.rollback_to(target)).await.map_err(|e| Error::Sync(e.to_string()))?;
                match rolled {
                    Ok(h) => {
                        tracing::warn!(peer = ip, from = tip.height, to = h, "fork detected, rolled back");
                        crate::intake::note_stall_reason("fork", &ip, format!("peer {ip} served block {} on another branch — rolled back {} → {}", group(blocks[0].height), group(tip.height), group(h)), tip.height);
                        crate::alerts::notify("fork", format!("fork detected via legacy peer {ip}: rolled back {} → {} (our blocks were orphaned)", group(tip.height), group(h)), false);
                    }
                    Err(e) => tracing::error!(error = %e, "rollback failed or refused (FinalityViolation = SHIP-35 hard mode protects a final block; otherwise undo records missing — resync from snapshot may be required)"),
                }
                fork_depth = (fork_depth * 3).min(crate::storage::UNDO_DEPTH);
                break;
            }
            let tx_count: usize = blocks.iter().map(|b| b.transactions.len()).sum();
            let newest = blocks.last().map(|b| (b.height, b.timestamp, b.generator_public_key.clone()));
            // headers only (no transactions) for the double-forge guard — cheap even for a catch-up batch
            let headers: Vec<Block> = blocks.iter().map(|b| Block { transactions: Vec::new(), ..b.clone() }).collect();
            match apply(storage, blocks, tip, opts.verify).await {
                Ok(new_tip) => {
                    fork_depth = 1;
                    if let Some((h, ts, gen)) = &newest {
                        crate::intake::record(crate::intake::Source::PullLegacy, &ip, *h, *ts, gen, &network);
                    }
                    crate::delegate::guard::on_accepted_batch(crate::intake::Source::PullLegacy, &ip, &headers, &network);
                    if from == to {
                        tracing::info!("Received new block at height {} with {} transactions from {}", group(to), tx_count, ip);
                    } else {
                        tracing::info!("Downloaded {} new blocks ({}..{}) accounting for a total of {} transactions from {}", to - from + 1, group(from), group(to), tx_count, ip);
                    }
                    if peer_height <= new_tip.height {
                        tracing::info!("Blockchain 100% in sync (height {})", group(new_tip.height));
                    }
                }
                Err(Error::StaleTip(msg)) => {
                    tracing::debug!(peer = ip, %msg, "blocks already applied by another intake path");
                    just_fetched = true;
                }
                Err(Error::FutureBlock(msg)) => {
                    // the peer accepted a block whose slot has not started (older node / same forger clock): retry
                    // after a second instead of parking the peer — it becomes valid once the slot starts
                    tracing::debug!(peer = ip, %msg, "future block not applied yet");
                    crate::intake::park_origin(headers.last().and_then(|b| b.id.as_deref()), crate::intake::Source::PullLegacy, ip.as_str());
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    just_fetched = true;
                }
                Err(e) => {
                    tracing::error!(peer = ip, error = %e, "peer blocks rejected, switching peer");
                    table.record_blocks_failure(&ip);
                    break;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Catch up, then follow; the peer table is re-probed in the background every `refresh_interval`.
pub async fn run(storage: Arc<Storage>, table: Arc<PeerTable>, opts: P2pOptions) -> Result<()> {
    table.refresh(PROBE_CONCURRENCY, PROBE_TIMEOUT).await;
    if let Some(node) = &opts.iroh {
        node.refresh_peers().await;
    }
    let refresher = {
        let table = table.clone();
        let iroh = opts.iroh.clone();
        let every = opts.refresh_interval;
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            tick.tick().await;
            loop {
                tick.tick().await;
                table.refresh(PROBE_CONCURRENCY, PROBE_TIMEOUT).await;
                if let Some(node) = &iroh {
                    node.refresh_peers().await;
                }
            }
        })
    };
    let result = async {
        loop {
            catch_up(storage.clone(), table.clone(), &opts).await?;
            follow_live(&storage, &table, &opts).await?;
        }
    }
    .await;
    refresher.abort();
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lagging_peer_switches_after_one_slot_only_when_the_network_is_ahead() {
        let t0 = Instant::now();
        let mut since = None;
        // followed peer stuck at our height, table sees 3 blocks more → lag starts, but not yet a slot old
        assert!(!lagging_peer(100, 100, 103, 8, t0, &mut since));
        assert!(since.is_some());
        assert!(!lagging_peer(100, 100, 103, 8, t0 + Duration::from_secs(7), &mut since));
        assert!(lagging_peer(100, 100, 103, 8, t0 + Duration::from_secs(8), &mut since), "one slot of lag → switch");
        // the peer has new blocks for us → never lagging, timer cleared
        assert!(!lagging_peer(104, 100, 104, 8, t0 + Duration::from_secs(20), &mut since));
        assert!(since.is_none());
        // only one block ahead in the table (normal propagation jitter) → not a lag
        assert!(!lagging_peer(100, 100, 101, 8, t0 + Duration::from_secs(30), &mut since));
        assert!(since.is_none());
        // peer behind us (it will catch up from us) but nobody ahead → not a lag
        assert!(!lagging_peer(98, 100, 100, 8, t0 + Duration::from_secs(40), &mut since));
        assert!(since.is_none());
    }
}
