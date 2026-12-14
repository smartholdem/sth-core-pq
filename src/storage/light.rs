//! Author: TechnoL0g
//!
//! Light node (`storage.light`, off by default, relay or delegate). The state (wallets, votes, tokens, sObjects) never needs old blocks,
//! so a light node deletes blocks deeper than `light_keep_blocks` from the cold store together with their transaction
//! index. Consensus, forging and rollback (`UNDO_DEPTH`) only use recent blocks and are not affected.
//!
//! A prune never edits a file in place: the kept tail of `blocks.zst` / `blocks.zix` / `txs.dat` is copied byte for
//! byte into new generation files (`blocks-<n>.zst`, `blocks-<n>.zix`, `txs-<n>.dat`) and new segments, fsynced and read
//! back, then one manifest write switches to them. A crash before that write leaves the old files in use (the new
//! ones are swept at the next start); after it the old files are swept. Only heights whose transaction index already
//! lives in the flat files are pruned, so sled never keeps records of a deleted block.
//! Pruning is irreversible: turning `light` off keeps the node working on what it has; a full history needs a resync.

use super::cold::{io, lock, read_at, sync_dir, write_synced, Cold, SegSet, DAT, FORMAT, IDX, TX_REC};
use super::*;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Write};
use std::sync::atomic::Ordering;
use std::sync::Mutex;

/// Bytes copied per read while a prune copies the kept tail of a file.
const COPY_PIECE: u64 = 1 << 20;
/// Records read per step while a segment is filtered.
const SEG_PIECE: u64 = 1 << 16;
/// Smallest `light_keep_blocks` the node accepts (rollback depth + round checks + margin).
pub const LIGHT_MIN_KEEP: u64 = 10_000;

/// `/api/node/status` → `nodeType`, `sth-core info`.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LightStatus {
    /// `storage.light` is on for this process.
    pub enabled: bool,
    pub keep_blocks: u64,
    /// First height still stored (0 = full history).
    pub pruned_below: u64,
    pub pruned_txs: u64,
}

fn is_generation(name: &str) -> bool {
    let gen = |p: &str, ext: &[&str]| name.strip_prefix(p).is_some_and(|r| ext.iter().any(|e| r.ends_with(e)));
    name == DAT || name == IDX || name == super::cold::TXS || gen("blocks-", &[".zst", ".zix", ".tmp"]) || gen("txs-", &[".dat", ".tmp"])
}

/// Copy `[from, to)` of `src` into a new fsynced file at `dst` and compare it with the source.
fn copy_tail(src: &Mutex<File>, from: u64, to: u64, dst: &Path) -> Result<()> {
    write_synced(dst, |w| {
        let mut at = from;
        while at < to {
            let mut buf = vec![0u8; (to - at).min(COPY_PIECE) as usize];
            read_at(src, at, &mut buf).map_err(|e| std::io::Error::other(e.to_string()))?;
            w.write_all(&buf)?;
            at += buf.len() as u64;
        }
        Ok(())
    })?;
    let mut r = BufReader::new(File::open(dst).map_err(io)?);
    let mut at = from;
    while at < to {
        let n = (to - at).min(COPY_PIECE) as usize;
        let (mut a, mut b) = (vec![0u8; n], vec![0u8; n]);
        read_at(src, at, &mut a)?;
        r.read_exact(&mut b).map_err(io)?;
        if a != b {
            return Err(Error::Sync(format!("light node: copy of {} differs from its source — nothing was pruned", dst.display())));
        }
        at += n as u64;
    }
    if r.read(&mut [0u8; 1]).map_err(io)? != 0 {
        return Err(Error::Sync(format!("light node: copy of {} is longer than its source — nothing was pruned", dst.display())));
    }
    Ok(())
}

/// Every record of the set that `keep` accepts (segments read in bounded pieces).
fn filtered<const R: usize>(set: &SegSet<R>, keep: impl Fn(&[u8; R]) -> bool) -> Result<Vec<[u8; R]>> {
    let mut out = Vec::new();
    for s in set.list() {
        let mut i = 0;
        while i < s.meta.count {
            let n = (s.meta.count - i).min(SEG_PIECE);
            out.extend(SegSet::<R>::read(&s, i, n as usize)?.into_iter().filter(|r| keep(r)));
            i += n;
        }
    }
    Ok(out)
}

fn tail_u32(rec: &[u8]) -> u64 {
    u64::from(u32::from_be_bytes(rec[rec.len() - 4..].try_into().expect("4 bytes")))
}

impl Cold {
    /// Delete block / transaction files of earlier generations that the manifest does not use (left by a prune or a crash).
    pub(super) fn sweep_generations(&self) {
        let m = self.manifest();
        if m.version < FORMAT {
            return;
        }
        let live = [m.dat_file.clone(), m.idx_file.clone(), m.tx.dat_file.clone()];
        let live = |n: &str| live.iter().any(|l| l == n) || (n == DAT && m.dat_file.is_empty()) || (n == IDX && m.idx_file.is_empty()) || (n == super::cold::TXS && m.tx.dat_file.is_empty());
        for e in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if is_generation(&name) && !live(&name) {
                tracing::info!(file = %name, "cold store: removing a file of an earlier generation (light node prune)");
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

impl Storage {
    /// Light node: heights below this are due for pruning (0 = light mode off).
    pub(super) fn light_floor(&self, c: &Cold) -> Result<u64> {
        let keep = c.light_keep.load(Ordering::Relaxed);
        if keep == 0 {
            return Ok(0);
        }
        Ok(self.get_last_height()?.saturating_sub(keep))
    }

    /// First height still stored after a light-node prune; 0 = full history.
    pub fn pruned_below(&self) -> u64 {
        self.cold.as_ref().map(|c| c.manifest().pruned_below).unwrap_or(0)
    }

    /// Light node = light mode on, or history already pruned.
    pub fn light_status(&self) -> LightStatus {
        let Some(c) = &self.cold else { return LightStatus::default() };
        let m = c.manifest();
        LightStatus { enabled: c.light_keep.load(Ordering::Relaxed) > 0, keep_blocks: c.light_keep.load(Ordering::Relaxed), pruned_below: m.pruned_below, pruned_txs: m.tx.base }
    }

    /// `full` or `light` (a pruned database stays light even with the mode switched off).
    pub fn node_type(&self) -> &'static str {
        let s = self.light_status();
        if s.enabled || s.pruned_below > 0 { "light" } else { "full" }
    }

    /// Error for tools that need the whole chain (audit, snapshot) on a pruned database.
    pub fn require_full_history(&self, what: &str) -> Result<()> {
        match self.pruned_below() {
            0 => Ok(()),
            h => Err(Error::Config(format!("{what} needs the full chain, but this is a light node: blocks below {h} were pruned — run it on a full node"))),
        }
    }

    /// Test / tuning hook: blocks kept by the light node and the minimum prune step.
    pub fn set_light_tuning(&self, keep: u64, step: u64) {
        if let Some(c) = &self.cold {
            c.light_keep.store(keep, Ordering::Relaxed);
            c.light_step.store(step.max(1), Ordering::Relaxed);
        }
    }

    /// (index of the first kept chunk, its first height) when a prune is due.
    fn light_target(&self, c: &Cold) -> Result<Option<(usize, u64)>> {
        if !c.blocks_enabled || !c.tx_enabled || c.tx_damaged || c.v1.is_some() {
            return Ok(None);
        }
        let floor = self.light_floor(c)?;
        let m = c.manifest();
        if floor == 0 || m.version < FORMAT || m.last == 0 {
            return Ok(None);
        }
        // only heights whose transaction index already left sled, and only blocks the cold store holds
        let target = floor.min(m.tx.height + 1).min(m.last);
        let chunks = c.chunks.read().unwrap_or_else(|e| e.into_inner());
        let Some(k) = chunks.partition_point(|x| x.0 <= target).checked_sub(1) else { return Ok(None) };
        let first = chunks[k].0;
        if k == 0 || first < m.first + c.light_step.load(Ordering::Relaxed) {
            return Ok(None);
        }
        Ok(Some((k, first)))
    }

    /// Light node: delete round snapshots (`rd:`) and missed-slot records (`mb:`) of heights below the pruned floor —
    /// the bulk of the main database on mainnet (~2 KB per round since genesis). Rounds stay from two before the round
    /// of the first kept block; missed totals (`ms:`) are kept. The deletions count toward the automatic main-database
    /// rebuild at the next start (that is when the file shrinks). Returns the records deleted.
    pub fn light_prune_state(&self) -> Result<u64> {
        let Some(c) = &self.cold else { return Ok(0) };
        let floor = c.manifest().pruned_below;
        if c.light_keep.load(Ordering::Relaxed) == 0 || floor == 0 {
            return Ok(0);
        }
        let n = u64::from(self.network.milestone(floor).active_delegates).max(1);
        let keep_round = crate::delegate::round::round_info(floor, n).round.saturating_sub(2);
        let mut deleted = 0u64;
        for (prefix, below) in [(PREFIX_ROUND, keep_round), (PREFIX_MISSED_AT, floor)] {
            loop {
                let mut batch = sled::Batch::default();
                let mut n = 0u64;
                for item in self.tree.scan_prefix(prefix) {
                    let (k, _) = item?;
                    let at = k.get(prefix.len()..).and_then(|b| b.try_into().ok()).map(u64::from_be_bytes).unwrap_or(u64::MAX);
                    if at >= below || n >= 10_000 {
                        break;
                    }
                    batch.remove(k);
                    n += 1;
                }
                if n == 0 {
                    break;
                }
                self.tree.apply_batch(batch)?;
                deleted += n;
            }
        }
        if deleted > 0 {
            c.note_removed(&self.tree, deleted)?;
            tracing::info!(records = deleted, keep_from_round = keep_round, "light node: old round snapshots and missed-slot records deleted (the main database shrinks at the next start)");
        }
        Ok(deleted)
    }

    pub fn light_due(&self) -> bool {
        self.cold.as_ref().is_some_and(|c| matches!(self.light_target(c), Ok(Some(_))))
    }

    /// Delete blocks deeper than the light window and their transaction index. Returns the blocks deleted.
    pub fn light_prune(&self) -> Result<u64> {
        let Some(c) = &self.cold else { return Ok(0) };
        let _writer = lock(&c.write_lock);
        let Some((k, first)) = self.light_target(c)? else { return Ok(0) };
        let m = c.next_manifest();
        let seq = m.seg_seq;
        let kept: Vec<(u64, u64)> = c.chunks.read().unwrap_or_else(|e| e.into_inner())[k..].to_vec();
        let cut = kept[0].1;
        let (dat_name, idx_name, txs_name) = (format!("blocks-{seq:08}.zst"), format!("blocks-{seq:08}.zix"), format!("txs-{seq:08}.dat"));
        let path = |n: &str| c.dir.join(n);
        let started = std::time::Instant::now();

        // blocks: the kept chunks byte for byte, offsets shifted
        copy_tail(&c.dat, cut, m.dat_len, &path(&dat_name))?;
        let shifted: Vec<(u64, u64)> = kept.iter().map(|(h, off)| (*h, off - cut)).collect();
        write_synced(&path(&idx_name), |w| shifted.iter().try_for_each(|(h, off)| w.write_all(&[h.to_le_bytes(), off.to_le_bytes()].concat())))?;
        let mut bids = filtered(&c.bids, |r| tail_u32(r) >= first)?;
        if bids.len() as u64 != m.last - first + 1 {
            return Err(Error::Sync(format!("light node: block id index holds {} of {} kept blocks — nothing was pruned", bids.len(), m.last - first + 1)));
        }
        let bid_seg = c.bids.write(seq + 1, &mut bids)?;

        // transaction index: records of kept heights
        let (base, count) = (m.tx.base, m.tx.count);
        let new_base = c.tx_ordinal(first, base, count)?;
        copy_tail(&c.txs, (new_base - base) * TX_REC as u64, (count - base) * TX_REC as u64, &path(&txs_name))?;
        let mut ids = filtered(&c.tx_ids, |r| tail_u32(r) >= new_base)?;
        if ids.len() as u64 != count - new_base {
            return Err(Error::Sync(format!("light node: transaction id index holds {} of {} kept transactions — nothing was pruned", ids.len(), count - new_base)));
        }
        let mut wts = filtered(&c.tx_wt, |r| tail_u32(r) >= new_base)?;
        let id_seg = c.tx_ids.write(seq + 2, &mut ids)?;
        let wt_seg = c.tx_wt.write(seq + 3, &mut wts)?;

        let mut n = m.clone();
        (n.first, n.dat_len, n.chunks, n.pruned_below) = (first, m.dat_len - cut, kept.len() as u64, first);
        (n.dat_file, n.idx_file, n.segs, n.seg_seq) = (dat_name.clone(), idx_name.clone(), vec![bid_seg.meta.clone()], seq + 4);
        (n.tx.base, n.tx.dat_file, n.tx.id_segs, n.tx.wt_segs) = (new_base, txs_name.clone(), vec![id_seg.meta.clone()], vec![wt_seg.meta.clone()]);
        let rw = |name: &str| OpenOptions::new().read(true).write(true).open(path(name)).map_err(io);
        let (dat, idx, txs) = (rw(&dat_name)?, rw(&idx_name)?, rw(&txs_name)?);
        sync_dir(&c.dir);

        // the switch: one manifest write, then the handles (readers hold the chunk list / manifest while they read)
        self.tree.insert(Cold::manifest_key(), serde_json::to_vec(&n)?)?;
        self.tree.flush()?;
        let old: Vec<String> = [m.dat_name().to_string(), m.idx_name().to_string(), m.txs_name().to_string()].into_iter().chain(m.segs.iter().chain(&m.tx.id_segs).chain(&m.tx.wt_segs).map(|s| s.file.clone())).collect();
        {
            let mut chunks = c.chunks.write().unwrap_or_else(|e| e.into_inner());
            let mut state = c.state.write().unwrap_or_else(|e| e.into_inner());
            *lock(&c.dat) = dat;
            *lock(&c.idx) = idx;
            *lock(&c.txs) = txs;
            *lock(&c.cache) = None;
            *chunks = shifted;
            *state = n;
            c.bids.set(vec![bid_seg]);
            c.tx_ids.set(vec![id_seg]);
            c.tx_wt.set(vec![wt_seg]);
        }
        for f in old {
            let _ = std::fs::remove_file(path(&f));
        }
        let pruned = first - m.first;
        tracing::info!(blocks = pruned, transactions = new_base - base, first_kept = first, elapsed = ?started.elapsed(), "light node: old blocks and their transaction index deleted");
        Ok(pruned)
    }
}
