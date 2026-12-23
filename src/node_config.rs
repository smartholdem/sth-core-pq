//! Author: TechnoL0g
//!
//! Node configuration file (`node.yaml`, same style as the netfory headless seeder).
//! Every module (api, sync, p2p, rewards, mempool) has its own section so new modules — e.g. the
//! future delegate/forger module — plug in by adding a section without touching the others.

use crate::error::{Error, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

pub const DEFAULT_CONFIG_FILE: &str = "node.yaml";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct NodeConfig {
    pub network: String,
    /// Directory with `network.json`, `milestones.json`, `exceptions.json`, `genesisBlock.json[.gz]`
    /// (crypto-networks layout). Empty = embedded mainnet files. Lets a future milestone (e.g. forging
    /// parameters from block N) be rolled out by editing JSON only.
    pub network_dir: String,
    pub db_path: String,
    /// sled page cache in MiB (default 64). Lower it (16–32) on VPS with ≤1 GB RAM; sled may use ~2× this value.
    pub db_cache_mb: u32,
    /// 1 GB RAM profile: caps the sled page cache (≤ 16 MiB). Use on VPS with ≤ 1 GB RAM.
    pub low_memory: bool,
    /// Compact transaction index (0.27.0): indexes older than the hot window live in flat files of the cold store.
    pub history: HistoryConfig,
    /// Cold block store (0.26.0): blocks deeper than the undo margin live in flat files outside sled.
    pub cold_blocks: ColdBlocksConfig,
    /// `storage:` — light node mode for any node (relay or delegate).
    pub storage: StorageSection,
    /// Count the wallets for the startup banner (a full `w:` key scan, ~1–3 s on a mainnet database with a cold page
    /// cache). Informational only — the state itself lives in sled and is never regenerated at start (unlike the
    /// legacy "State Generation" steps); registered delegates are always counted (cheap `wu:` index).
    pub startup_scan: bool,
    /// Runtime freeze watchdog: abort (→ systemd restart) when the async runtime has not ticked for this many seconds
    /// (deadlock, swap thrash, disk stall — a frozen delegate misses every slot). 0 = never abort. Default 120.
    pub freeze_abort_secs: u64,
    /// SNTP server probed at start and every 10 minutes (`/api/ntfry/metrics.clock`, `clock-drift` alert above 1 s).
    pub ntp_server: String,
    pub api: ApiConfig,
    pub sync: SyncSection,
    pub p2p: P2pConfig,
    pub rewards: RewardsConfig,
    pub mempool: MempoolConfig,
    pub delegate: DelegateConfig,
    pub alerts: AlertsConfig,
    /// Mainnet lists fetched at start and merged in memory only (see `remote_lists`).
    pub remote_lists: RemoteListsConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RemoteListsConfig {
    pub enabled: bool,
    /// JSON array of iroh EndpointIds → added to `p2p.iroh.bootstrap`. Empty = skip.
    pub iroh_ids_url: String,
    /// JSON array of fraud wallet addresses → added to `mempool.antispam.deny_wallets`. Empty = skip.
    pub deny_wallets_url: String,
    pub timeout_secs: u64,
}

impl Default for RemoteListsConfig {
    fn default() -> Self {
        Self { enabled: true, iroh_ids_url: crate::remote_lists::DEFAULT_IROH_IDS_URL.into(), deny_wallets_url: crate::remote_lists::DEFAULT_DENY_WALLETS_URL.into(), timeout_secs: 8 }
    }
}

/// Operator alerts (Telegram / JSON webhook) for CHAIN STALLED, fork rollbacks and audit drift. Off unless a target is set.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AlertsConfig {
    pub enabled: bool,
    /// Bot token from @BotFather; the bot must be a member of the chat.
    pub telegram_bot_token: String,
    /// Chat / channel id (e.g. "-1001234567890"); get it from @userinfobot or the getUpdates API.
    pub telegram_chat_id: String,
    /// Any HTTPS endpoint receiving `POST {kind, text, at}` JSON (Slack/Discord bridges, n8n, own bot).
    pub webhook_url: String,
    /// Minimum seconds between two alerts of the same kind (recovery messages ignore it).
    pub cooldown_secs: u64,
    /// Name of THIS server in every message, e.g. "fsn-sth-01" (several nodes → one chat). Empty = hostname of the machine.
    pub node_name: String,
}

impl Default for AlertsConfig {
    fn default() -> Self {
        Self { enabled: true, telegram_bot_token: String::new(), telegram_chat_id: String::new(), webhook_url: String::new(), cooldown_secs: 600, node_name: String::new() }
    }
}

impl AlertsConfig {
    pub fn active(&self) -> bool {
        self.enabled && ((!self.telegram_bot_token.is_empty() && !self.telegram_chat_id.is_empty()) || !self.webhook_url.is_empty())
    }
}

/// `secrets: "one passphrase"` or `secrets: [..]` — operators copy the legacy delegates.json shape in both forms.
fn string_or_seq<'de, D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum V {
        One(String),
        Many(Vec<String>),
    }
    Ok(match V::deserialize(d)? {
        V::One(s) => vec![s],
        V::Many(v) => v,
    })
}

/// Forging module (off unless secrets are configured). Mirrors the legacy `delegates.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DelegateConfig {
    pub enabled: bool,
    /// Delegate passphrases (same meaning as `secrets` in the legacy delegates.json). A single string is accepted too,
    /// and an entry ending in `.json` is read as a legacy delegates file (same as `secrets_file`).
    #[serde(deserialize_with = "string_or_seq")]
    pub secrets: Vec<String>,
    /// Optional path to a legacy `delegates.json`; its `secrets` are merged with the list above.
    pub secrets_file: String,
    /// Quantum Shield stage C: passphrases of the delegates' ML-DSA-44 keys (the ones registered with `sth-cli pq-register`);
    /// matched to a delegate by its on-chain `pq_key`. `STH_DELEGATE_PQ_PASSPHRASE` is appended. Needed once `pq.blocks` is on.
    pub pq_secrets: Vec<String>,
    /// Legacy peers that receive every forged block via `postBlock`.
    pub broadcast_fanout: usize,
    /// Share (0.0–1.0) of responding peers (legacy + iroh) that must report our exact tip before forging.
    /// `0.0` = private / single-node network (`init newnet`): the node forges even when no peer answers.
    pub quorum_share: f64,
    /// Never forge with fewer than this many peers agreeing on our tip (default 3) — an isolated node
    /// must skip its slot instead of building a private fork.
    pub min_quorum_peers: usize,
    /// Minority rule (default true): when a block the previous forger made reached only a few peers (< 1/3 of the
    /// responders are ahead of us, the rest confirm our tip) and pulling it from them failed, forge on our tip from
    /// mid-slot on instead of skipping the slot at the deadline. `false` = always wait for the whole network.
    pub forge_over_minority: bool,
    /// Announce over iroh gossip (signed by the delegate key) that these delegates forge on a Rust node,
    /// so every metrics page can show "N of 21 delegates on Rust". Public keys are public anyway.
    pub announce: bool,
    /// Double-forge guard: a delegate key loaded on two nodes at once is detected and (mode yield) its slots are skipped
    /// here so the network is not split. See `delegate::guard`.
    pub guard: DoubleForgeGuardConfig,
    /// Deprecated alias (0.29.0) of `storage.light` / `storage.light_keep_blocks`; not written to new configs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub light: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub light_keep_blocks: Option<u64>,
}

/// `storage:` — light node (optional, off by default, any node type): keep only the newest `light_keep_blocks` blocks and
/// their transaction index, delete everything deeper. State, consensus, forging and relaying are unchanged; old blocks /
/// transactions are not served (API 404, P2P empty). Irreversible: a full history again needs a resync from scratch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct StorageSection {
    pub light: bool,
    pub light_keep_blocks: u64,
}

impl Default for StorageSection {
    fn default() -> Self {
        Self { light: false, light_keep_blocks: 1_000_000 }
    }
}

impl Default for DelegateConfig {
    fn default() -> Self {
        Self { enabled: false, secrets: Vec::new(), secrets_file: String::new(), pq_secrets: Vec::new(), broadcast_fanout: 6, quorum_share: 0.5, min_quorum_peers: 3, forge_over_minority: true, announce: true, guard: DoubleForgeGuardConfig::default(), light: None, light_keep_blocks: None }
    }
}

/// What the double-forge guard does when a block signed by one of OUR keys arrives from the network.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum GuardMode {
    /// Log + alert only; the forger keeps its slots (operator must act).
    Alert,
    /// Log + alert and skip this key's slots while foreign blocks keep coming (default).
    Yield,
}

/// `delegate.guard` — optional module, on by default (never changes consensus, only whether THIS node forges).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DoubleForgeGuardConfig {
    pub enabled: bool,
    pub mode: GuardMode,
    /// Yield window: a foreign block by our key within the last N rounds keeps the key's slots skipped (default 2).
    pub rounds: u64,
}

impl Default for DoubleForgeGuardConfig {
    fn default() -> Self {
        Self { enabled: true, mode: GuardMode::Yield, rounds: 2 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ApiConfig {
    pub enabled: bool,
    /// Keep 127.0.0.1 — the API is a local bridge for netfory-provider, never public.
    pub host: String,
    pub port: u16,
    /// Operator metrics page (HTML): at `http://host:port/` or on `metrics_listen` when set.
    pub page_metrics: bool,
    /// Separate bind address for the metrics page, e.g. "0.0.0.0:4888" (serves `/` + `/api/ntfry/*` only). Empty = main API.
    pub metrics_listen: String,
    /// Browser origins allowed by CORS (both API and metrics ports). Empty = CORS off; `["*"]` = any origin.
    pub cors_origins: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SyncSection {
    /// Legacy REST nodes used for bootstrap / relay fallback.
    pub rest_nodes: Vec<String>,
    pub verify_blocks: bool,
    pub concurrency: usize,
    /// Ready database (`.tgz` of a `data` folder, current layout) installed when `db_path` holds no database yet;
    /// empty = skip. Tried before `bootstrap_snapshot`.
    pub bootstrap_data: String,
    /// Snapshot used when the database is empty: a dump path, `latest`, or empty to skip.
    pub bootstrap_snapshot: String,
    pub fast_import: bool,
    pub snapshot_dir: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct P2pConfig {
    /// Follow the chain over the legacy P2P port (IP peers) instead of REST polling.
    pub legacy_enabled: bool,
    pub legacy_port: u16,
    /// Extra seed IPs (merged with peers.json + built-in seeds unless `use_peer_list` is false).
    pub legacy_peers: Vec<String>,
    /// Load the published peers.json at start.
    pub use_peer_list: bool,
    /// Inbound legacy P2P server — default "0.0.0.0:4001" (every PQ node with a public IP is a block source for the
    /// others over the second transport; also what a netfory-provider `local_ws_url: ws://127.0.0.1:4001` proxies).
    /// Empty = disabled (e.g. a node behind NAT without port forwarding).
    pub legacy_listen: String,
    /// Public address of our legacy port announced to Rust peers over iroh (`ip:4001`), e.g. for gateway nodes.
    pub legacy_public_addr: String,
    /// Peers pulled from concurrently during catch-up (400 blocks each).
    pub parallel_peers: usize,
    /// Peers a new transaction is relayed to.
    pub relay_fanout: usize,
    /// Seconds between peer-table health probes.
    pub refresh_secs: u64,
    /// Web 4.0 layer: iroh endpoint + gossip (runs next to the legacy port until the network migrates).
    pub iroh: IrohConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct IrohConfig {
    pub enabled: bool,
    /// File holding the 32-byte Ed25519 secret key (hex). Created on first start; the EndpointId is derived from it.
    pub secret_key_file: String,
    /// EndpointIds (z-base-32 / hex) of nodes to join the gossip swarm through.
    pub bootstrap: Vec<String>,
    /// Serve `GetStatus` / `GetBlocks` to other iroh nodes.
    pub serve_blocks: bool,
    /// Use relay servers for NAT traversal (turn off for LAN-only setups). Relays used = NETFORY n1
    /// (built in, `N1_RELAYS`) + public n0 (`relay_n0`) + `relays`.
    pub relay: bool,
    /// Also use the public n0 relay servers (use1/usw1/euc1/aps1.relay.n0.iroh.link). Off by default since 0.25.19:
    /// they are rate-limited ("not for production" per n0) and win the latency race against n1, then drop wallet handshakes.
    pub relay_n0: bool,
    /// Extra relay URLs (`https://relay.example.org`), e.g. your own iroh-relay.
    pub relays: Vec<String>,
    /// Relay guard module: removes a non-protected relay from the map after repeated handshake timeouts through it.
    pub relay_guard: RelayGuardConfig,
    /// sthpq address book: n0-free peer discovery (signed dial records over gossip / RPC / legacy port 4001).
    pub discovery: DiscoveryConfig,
    /// SHIP-44: REST-over-iroh (`netfory/api/1`) and push subscriptions (`sth/events/1`) for wallets.
    pub wallet_api: WalletApiConfig,
    /// SHIP-44 browser bridge: WebSocket ⇄ iroh for web wallets (any node may run it; Service Nodes typically do).
    pub ws_bridge: WsBridgeConfig,
}

/// Mainnet PQ nodes every new node dials first (`sth-core init` writes them into node.yaml; edit for other networks).
pub const MAINNET_IROH_BOOTSTRAP: [&str; 1] = ["d8c32e15974a4197f16d61b7cc03e4be4338cde2deca6310589584adbc465bf6"];

impl Default for IrohConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            secret_key_file: "./iroh.key".into(),
            bootstrap: MAINNET_IROH_BOOTSTRAP.iter().map(|s| s.to_string()).collect(),
            serve_blocks: true,
            relay: true,
            relay_n0: false,
            relays: Vec::new(),
            relay_guard: RelayGuardConfig::default(),
            discovery: DiscoveryConfig::default(),
            wallet_api: WalletApiConfig::default(),
            ws_bridge: WsBridgeConfig::default(),
        }
    }
}

/// `p2p.iroh.discovery` — sthpq address book module (see `p2p_iroh::addrbook`). `bootstrap` entries may carry a
/// direct address as `<EndpointId>@<ip>:<udp port>` so the first contact needs neither n0 DNS nor a relay.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DiscoveryConfig {
    pub enabled: bool,
    /// Fixed UDP port for the iroh endpoint (0 = random, changes on every start). Gateways should pin it (e.g. 4004).
    pub listen_port: u16,
    /// Public `ip:port` of this node announced in its record (empty = only the addresses iroh discovers itself).
    pub external_addr: String,
    /// How often the own record (+ fresh peers) is gossiped.
    pub announce_secs: u64,
    /// A peer silent for this many days is forgotten (Bitcoin addrman style).
    pub expire_days: u64,
    pub max_entries: usize,
    /// Keep the n0 DNS service (`dns.iroh.link`) as publish/resolve fallback. `false` = preset `Minimal`: the node
    /// never talks to n0 (address book + Mainline DHT only).
    pub n0_dns: bool,
    /// Publish/resolve pkarr records in the BitTorrent Mainline DHT (BEP-44, same scheme as NETFORY clients).
    pub mainline: bool,
    /// Extra DHT bootstrap nodes (`host:port`) added to the public routers, e.g. NETFORY seeders.
    pub mainline_bootstrap: Vec<String>,
    /// UDP port of the DHT socket (0 = random).
    pub mainline_port: u16,
    /// Run the DHT socket in server mode (answers other nodes' queries) — turns a gateway into a DHT bootstrap node for
    /// the network (`mainline_bootstrap: ["<ip>:<mainline_port>"]` on the others). Needs `mainline_port` open (UDP).
    pub mainline_server: bool,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self { enabled: true, listen_port: 4004, external_addr: String::new(), announce_secs: 1800, expire_days: 30, max_entries: 2000, n0_dns: true, mainline: true, mainline_bootstrap: Vec::new(), mainline_port: 0, mainline_server: false }
    }
}

/// `p2p.iroh.relay_guard` — optional module (see `p2p_iroh::relay_guard`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RelayGuardConfig {
    pub enabled: bool,
    /// Handshake timeouts through one relay within `window_secs` that get it removed from the relay map.
    pub max_failures: usize,
    pub window_secs: u64,
}

impl Default for RelayGuardConfig {
    fn default() -> Self {
        Self { enabled: true, max_failures: 5, window_secs: 600 }
    }
}

/// `ws://<listen>/ws/events[/<EndpointId>]` and `/ws/api[/<EndpointId>]` — one WebSocket message = one protocol frame.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WsBridgeConfig {
    pub enabled: bool,
    /// Bind address; put nginx/TLS in front for `wss://` (see docs/nginx).
    pub listen: String,
    /// EndpointId used when the URL names no node; empty = this node.
    pub default_node: String,
}

impl Default for WsBridgeConfig {
    fn default() -> Self {
        Self { enabled: false, listen: "0.0.0.0:4005".into(), default_node: String::new() }
    }
}

/// SHIP-44 wallet protocols. Defaults are sized for a 1–2 GB RAM node: an idle QUIC connection costs ~60–100 KB,
/// so 2000 connections stay under ~200 MB next to the sled cache. 4 GB → 5000, 8 GB → 10000.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WalletApiConfig {
    pub enabled: bool,
    /// Simultaneous wallet connections (requests + event sessions); 0 = unlimited.
    pub max_connections: usize,
    /// Addresses one event session may subscribe to.
    pub max_addresses: usize,
    /// API requests per second per EndpointId (burst 2×); 0 = unlimited.
    pub rate_limit_rps: u32,
    /// An event session without any command (`ping`) for this long is closed.
    pub idle_timeout_secs: u64,
    /// Print the node's `api://<EndpointId>/sth-core` URL as a QR code in the startup banner (mobile wallets pair by scanning).
    pub startup_qr: bool,
}

impl Default for WalletApiConfig {
    fn default() -> Self {
        Self { enabled: true, max_connections: 2000, max_addresses: 64, rate_limit_rps: 20, idle_timeout_secs: 300, startup_qr: true }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RewardsConfig {
    /// Reserved for future relay / gateway rewards (block distribution, snapshots) — NOT used yet and NOT the
    /// delegate's reward: block rewards always go to the forging delegate's own wallet (`delegate.secrets`).
    pub reward_address: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MempoolConfig {
    pub max_size: usize,
    /// Byte budget of the pool (wire bytes of pending transactions). Keeps 2.5 KB Quantum Shield (v3) transactions from
    /// crowding out ordinary 160-byte ones when the count limit alone would still allow it.
    pub max_bytes: usize,
    /// Fee policy of THIS node's pool — a per-node setting, not a consensus rule (blocks are never rejected for it).
    pub dynamic_fees: DynamicFeesConfig,
    /// Legacy `transactionPool.maxTransactionAge`: a pending transaction the network has not forged within this many
    /// blocks is dropped (2700 ≈ 6 h). 0 = keep forever (not recommended: stuck nonces block the sender).
    pub max_age_blocks: u64,
    /// Re-relay pending transactions to legacy peers / iroh gossip every this many blocks (0 = only once, on arrival).
    pub rebroadcast_blocks: u64,
    /// Do the legacy (Core 3.8.2) peers run `dynamicFees`? `false` = their pools take exactly the static fee, so a cheaper
    /// transaction is forged only by PQ delegates — the fee advisor (`Mempool::fee_hint`) warns wallets about it.
    pub legacy_dynamic_fees: bool,
    /// Flood policy of THIS node's pool (per-sender caps, per-peer budgets / bans, replace-by-fee) — not consensus.
    pub antispam: crate::antispam::AntiSpamConfig,
}

/// Legacy `transactionPool.dynamicFees`: minimum fee = `(addon_bytes[type] + wire bytes) × satoshi_per_byte`.
/// Off = a core transaction must carry exactly the static fee of its type (legacy behaviour with dynamic fees disabled).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct DynamicFeesConfig {
    pub enabled: bool,
    /// Smartoshi per byte a transaction must pay to enter the pool.
    pub min_fee_pool: u64,
    /// Smartoshi per byte a transaction must pay to be relayed (accepted but kept local below it).
    pub min_fee_broadcast: u64,
    /// Virtual extra bytes per core type name (`transfer`, `vote`, `delegateRegistration`, ...).
    pub addon_bytes: std::collections::BTreeMap<String, u64>,
}

impl DynamicFeesConfig {
    /// Minimum fee for a transaction of `type_name` weighing `bytes` at `satoshi_per_byte`.
    pub fn min_fee(&self, type_name: &str, bytes: usize, satoshi_per_byte: u64) -> u64 {
        self.addon(type_name).saturating_add(bytes as u64).saturating_mul(satoshi_per_byte.max(1))
    }

    /// Addon bytes of a fee type. Type 5 is the Netfory content pointer: node.yaml spells it `ntfry` (default), the
    /// legacy key `ipfs` (old configs, legacy API JSON) is still accepted.
    pub fn addon(&self, type_name: &str) -> u64 {
        let legacy = |k: &str| if k == "ipfs" { Some("ntfry") } else if k == "ntfry" { Some("ipfs") } else { None };
        self.addon_bytes.get(type_name).or_else(|| legacy(type_name).and_then(|k| self.addon_bytes.get(k))).copied().unwrap_or(0)
    }

    /// `addonBytes` for the legacy API JSON: `ntfry` published under both names so old wallets keep reading `ipfs`.
    pub fn addon_bytes_api(&self) -> std::collections::BTreeMap<String, u64> {
        let mut m = self.addon_bytes.clone();
        let ntfry = self.addon("ntfry");
        m.insert("ntfry".into(), ntfry);
        m.insert("ipfs".into(), ntfry);
        m
    }
}

impl Default for DynamicFeesConfig {
    fn default() -> Self {
        let addon_bytes = [
            ("transfer", 100), ("secondSignature", 250), ("delegateRegistration", 400_000), ("vote", 100), ("multiSignature", 500),
            ("ntfry", 250), ("multiPayment", 500), ("delegateResignation", 100), ("htlcLock", 100), ("htlcClaim", 0), ("htlcRefund", 0),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        Self { enabled: true, min_fee_pool: 3_000, min_fee_broadcast: 3_000, addon_bytes }
    }
}

/// `cold_blocks:` — flat-file store for blocks deeper than `UNDO_DEPTH + 100` (the bulk of sled's memory on mainnet).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ColdBlocksConfig {
    /// false = blocks stay in sled (an existing cold store keeps being used — the blocks live there).
    pub enabled: bool,
    /// Directory of the flat files; empty = `<db_path>/cold`.
    pub path: String,
}

impl Default for ColdBlocksConfig {
    fn default() -> Self {
        Self { enabled: true, path: String::new() }
    }
}

/// `history:` — where the transaction indexes older than the hot window are kept.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct HistoryConfig {
    /// true = transaction indexes older than `hot_window` move from sled to compact flat files in the cold store
    /// directory; false = they stay in sled (already moved ones keep being read from the files).
    pub enabled: bool,
    /// Ignored since 0.27.0 (the files live in the cold store directory, `cold_blocks.path`).
    pub path: String,
    /// Ignored since 0.27.0 (flat files need no cache).
    pub cache_mb: u32,
    /// Newest transactions whose indexes stay in the main database.
    pub hot_window: u64,
    /// Ignored since 0.27.0 (moved records always leave the main database after verification).
    pub prune_migrated: bool,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self { enabled: true, path: String::new(), cache_mb: 8, hot_window: crate::storage::HOT_TX_WINDOW, prune_migrated: true }
    }
}

impl NodeConfig {
    /// Main sled cache after the `low_memory` cap.
    pub fn effective_db_cache_mb(&self) -> u32 {
        if self.low_memory { self.db_cache_mb.min(16) } else { self.db_cache_mb }
    }

    /// Storage layout of this node; `rebuild` lets the open call rebuild the main database when it is due.
    pub fn storage_options(&self, rebuild: bool) -> crate::storage::StorageOptions {
        let c = &self.cold_blocks;
        crate::storage::StorageOptions {
            cache_mb: self.effective_db_cache_mb(),
            history: self.history_options(),
            cold: crate::storage::ColdOptions {
                enabled: c.enabled,
                path: (!c.path.trim().is_empty()).then(|| std::path::PathBuf::from(c.path.trim())),
                light_keep: if self.light_enabled() { self.light_keep_blocks() } else { 0 },
                ..Default::default()
            },
            rebuild,
        }
    }

    pub fn history_options(&self) -> crate::storage::HistoryOptions {
        let h = &self.history;
        crate::storage::HistoryOptions {
            enabled: h.enabled,
            hot_window: h.hot_window,
        }
    }
}

impl Default for NodeConfig {
    fn default() -> Self {
        Self {
            network: "mainnet".into(),
            network_dir: String::new(),
            freeze_abort_secs: 120,
            ntp_server: "pool.ntp.org".into(),
            db_path: "./data".into(),
            db_cache_mb: 64,
            low_memory: false,
            history: HistoryConfig::default(),
            cold_blocks: ColdBlocksConfig::default(),
            storage: StorageSection::default(),
            startup_scan: true,
            api: ApiConfig::default(),
            sync: SyncSection::default(),
            p2p: P2pConfig::default(),
            rewards: RewardsConfig::default(),
            mempool: MempoolConfig::default(),
            delegate: DelegateConfig::default(),
            alerts: AlertsConfig::default(),
            remote_lists: RemoteListsConfig::default(),
        }
    }
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self { enabled: true, host: "127.0.0.1".into(), port: 4003, page_metrics: false, metrics_listen: String::new(), cors_origins: Vec::new() }
    }
}

impl Default for SyncSection {
    fn default() -> Self {
        Self {
            rest_nodes: crate::sync::NODES.iter().map(|s| s.to_string()).collect(),
            verify_blocks: true,
            concurrency: 8,
            bootstrap_data: crate::data_snapshot::DEFAULT_DATA_SNAPSHOT_URL.into(),
            bootstrap_snapshot: "latest".into(),
            fast_import: true,
            snapshot_dir: "./snapshots".into(),
        }
    }
}

impl Default for P2pConfig {
    fn default() -> Self {
        Self {
            legacy_enabled: true,
            legacy_port: crate::p2p_legacy::DEFAULT_P2P_PORT,
            legacy_peers: Vec::new(),
            use_peer_list: true,
            legacy_listen: "0.0.0.0:4001".into(),
            legacy_public_addr: String::new(),
            parallel_peers: 4,
            relay_fanout: 20,
            refresh_secs: 60,
            iroh: IrohConfig::default(),
        }
    }
}

impl Default for RewardsConfig {
    fn default() -> Self {
        Self { reward_address: String::new() }
    }
}

impl Default for MempoolConfig {
    fn default() -> Self {
        Self { max_size: 5_000, max_bytes: 8 * 1024 * 1024, dynamic_fees: DynamicFeesConfig::default(), max_age_blocks: 2700, rebroadcast_blocks: 30, legacy_dynamic_fees: false, antispam: Default::default() }
    }
}

impl NodeConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path).map_err(|e| Error::Config(format!("cannot read {}: {e}", path.display())))?;
        let mut cfg = Self::parse(&raw).map_err(|e| Error::Config(format!("{}: {e}", path.display())))?;
        // network files live next to node.yaml (init newnet writes `network_dir: .`) — works from any cwd
        let dir = cfg.network_dir.trim();
        if !dir.is_empty() && Path::new(dir).is_relative() {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                cfg.network_dir = parent.join(dir).display().to_string();
            }
        }
        if cfg.delegate.light.is_some() || cfg.delegate.light_keep_blocks.is_some() {
            tracing::warn!(file = %path.display(), "delegate.light / delegate.light_keep_blocks are deprecated (still honoured) — move them to the storage: section");
        }
        Ok(cfg)
    }

    pub fn parse(yaml: &str) -> Result<Self> {
        let cfg: Self = serde_yaml::from_str(yaml).map_err(|e| Error::Config(e.to_string()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// `node.yaml` in the working directory when present, built-in defaults otherwise.
    pub fn load_or_default(explicit: Option<&Path>) -> Result<Self> {
        match explicit {
            Some(p) => Self::load(p),
            None => {
                let p = Path::new(DEFAULT_CONFIG_FILE);
                if p.exists() {
                    tracing::info!(file = DEFAULT_CONFIG_FILE, "using configuration file");
                    Self::load(p)
                } else {
                    Ok(Self::default())
                }
            }
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.network != "mainnet" && self.network_dir.trim().is_empty() {
            return Err(Error::Config(format!("network '{}' needs network_dir with its files (see `sth-core init newnet`)", self.network)));
        }
        if !(0.0..=1.0).contains(&self.delegate.quorum_share) {
            return Err(Error::Config("delegate.quorum_share must be between 0.0 and 1.0".into()));
        }
        if self.delegate.min_quorum_peers == 0 {
            return Err(Error::Config("delegate.min_quorum_peers must be >= 1".into()));
        }
        let d = StorageSection::default();
        if self.delegate.light.is_some_and(|v| v != self.storage.light && self.storage.light != d.light) {
            return Err(Error::Config("storage.light and its old alias delegate.light have different values; keep only storage.light".into()));
        }
        if self.delegate.light_keep_blocks.is_some_and(|v| v != self.storage.light_keep_blocks && self.storage.light_keep_blocks != d.light_keep_blocks) {
            return Err(Error::Config("storage.light_keep_blocks and its old alias delegate.light_keep_blocks have different values; keep only storage.light_keep_blocks".into()));
        }
        if self.light_enabled() {
            if !self.cold_blocks.enabled || !self.history.enabled {
                return Err(Error::Config("storage.light needs cold_blocks.enabled: true and history.enabled: true (old data is deleted from the cold store)".into()));
            }
            if self.light_keep_blocks() < crate::storage::LIGHT_MIN_KEEP {
                return Err(Error::Config(format!("storage.light_keep_blocks must be >= {}", crate::storage::LIGHT_MIN_KEEP)));
            }
        }
        if self.history.hot_window < 1_000 {
            return Err(Error::Config("history.hot_window must be >= 1000".into()));
        }
        if self.p2p.parallel_peers == 0 {
            return Err(Error::Config("p2p.parallel_peers must be >= 1".into()));
        }
        if !self.rewards.reward_address.is_empty() && !crate::crypto::validate_address(&self.rewards.reward_address, self.network_byte()) {
            return Err(Error::Config(format!("rewards.reward_address {} is not a valid address", self.rewards.reward_address)));
        }
        Ok(())
    }

    pub fn network_byte(&self) -> u8 {
        self.load_network().map(|n| n.pubkey_hash).unwrap_or(63)
    }

    /// Network files from `network_dir`, or the embedded mainnet set.
    /// `storage.light`, or the deprecated `delegate.light` when only that one is set.
    pub fn light_enabled(&self) -> bool {
        self.storage.light || (self.storage.light == StorageSection::default().light && self.delegate.light == Some(true))
    }

    pub fn light_keep_blocks(&self) -> u64 {
        match self.delegate.light_keep_blocks {
            Some(v) if self.storage.light_keep_blocks == StorageSection::default().light_keep_blocks => v,
            _ => self.storage.light_keep_blocks,
        }
    }

    pub fn load_network(&self) -> Result<crate::config::Network> {
        if self.network_dir.trim().is_empty() {
            Ok(crate::config::Network::mainnet())
        } else {
            crate::config::Network::from_dir(Path::new(self.network_dir.trim()))
        }
    }

    /// Write the embedded network files into `dir` (crypto-networks layout) for local editing.
    pub fn export_network_files(dir: &Path) -> Result<()> {
        use crate::config::{MAINNET_EXCEPTIONS_JSON, MAINNET_GENESIS_GZ, MAINNET_MILESTONES_JSON, MAINNET_NETWORK_JSON};
        std::fs::create_dir_all(dir).map_err(|e| Error::Config(format!("cannot create {}: {e}", dir.display())))?;
        let write = |name: &str, bytes: &[u8]| -> Result<()> {
            let p = dir.join(name);
            std::fs::write(&p, bytes).map_err(|e| Error::Config(format!("cannot write {}: {e}", p.display())))
        };
        write("network.json", MAINNET_NETWORK_JSON.as_bytes())?;
        write("milestones.json", MAINNET_MILESTONES_JSON.as_bytes())?;
        write("exceptions.json", MAINNET_EXCEPTIONS_JSON.as_bytes())?;
        write("genesisBlock.json.gz", MAINNET_GENESIS_GZ)
    }

    /// Write the commented default config (no overwrite).
    pub fn write_default(path: &Path) -> Result<()> {
        if path.exists() {
            return Err(Error::Config(format!("{} already exists", path.display())));
        }
        std::fs::write(path, Self::default_yaml()).map_err(|e| Error::Config(format!("cannot write {}: {e}", path.display())))
    }

    pub fn default_yaml() -> String {
        let body = serde_yaml::to_string(&Self::default()).unwrap_or_default();
        format!(
            "# sth-core relay node configuration (generated by `sth-core init`)\n\
             # Sections map 1:1 to modules: api, sync, p2p, rewards, mempool, delegate.\n\
             #\n\
             # network_dir: optional folder with network.json / milestones.json / exceptions.json / genesisBlock.json[.gz]\n\
             #          (crypto-networks layout, `sth-core init --network-files` exports the embedded ones).\n\
             # db_cache_mb: sled page cache (MiB). 64 is fine for 2 GB+ RAM; use 16–32 on a 1 GB VPS (process RSS ≈ 2–3× this).\n\
             # low_memory: true = 1 GB RAM profile (main sled cache ≤ 16 MiB).
\
             # cold_blocks: blocks deeper than 1 100 from the tip move from sled to flat files (`path`, empty = <db_path>/cold).
\
             #          sled keeps metadata of every stored page in RAM, flat files do not — this is what cuts the node's RSS.
\
             #          The move runs in the background (resumable, verified before anything is removed from sled); the main
\
             #          database is rebuilt once at the next start after it (that restart releases the memory).
\
             #          Since 0.27.0 the files are compressed (a 0.26.0 store is converted once at start).
\
             # history: transaction indexes older than `hot_window` (50 000 newest transactions) move from sled to compact
\
             #          flat files in the cold store directory (enabled: true). Verified before anything leaves sled, resumable.
\
             # storage: light (false) = light node, for a relay or a delegate alike — keep only the newest light_keep_blocks\n\
             #          (1 000 000 ≈ 3 months, min 10 000) blocks and their transaction index, delete older history\n\
             #          (IRREVERSIBLE: a full node again needs a resync from scratch). Old blocks are not served to API / peers;\n\
             #          new nodes sync history from full nodes, so keep some full nodes in the network.\n\
             # startup_scan: count the wallets for the startup banner (full key scan, ~1–3 s on mainnet). Informational only —\n\
             #               the state is kept in sled incrementally; integrity is checked by `sth-core audit-all`, not at start.\n\
             # freeze_abort_secs: runtime freeze watchdog — an OS thread aborts the process (systemd restarts it) when the async\n\
             #          runtime has not ticked for this long (deadlock / swap thrash / disk stall). 0 = log only. Default 120.\n\
             # ntp_server: SNTP host probed at start and every 10 min; a clock off by >1 s raises a clock-drift alert\n\
             #          (negative slot delays on the metrics page = this machine's clock is behind the network).\n\
             # api:     local REST bridge for wallets / explorers / netfory-provider (keep host 127.0.0.1).\n\
             #          page_metrics: true serves the operator dashboard at http://host:port/ — or on its own address\n\
             #          with metrics_listen: \"0.0.0.0:4888\" (page + /api/ntfry/* only, safe to expose).\n\
             #          cors_origins: [] = CORS off (default); [\"http://localhost:3000\"] allows a browser app, [\"*\"] = any origin.\n\
             # sync:    legacy REST bootstrap nodes. While the database is empty: bootstrap_data (a .tgz of a ready `data`\n\
             #          folder, downloaded resumably and unpacked — no conversion; empty skips) is installed first,\n\
             #          otherwise bootstrap_snapshot is imported\n\
             #          (`latest` downloads from https://snapshots.smartholdem.io/, a path imports a local dump, empty skips).\n\
             # p2p:     legacy_enabled follows the chain through port 4001 (IP peers) with parallel_peers ranges in flight;\n\
             #          relay_fanout peers receive every accepted transaction.\n\
             #          legacy_listen: \"0.0.0.0:4001\" (default) = inbound legacy server, the second block transport between PQ nodes\n\
             #          (open TCP 4001); set \"\" behind NAT. GATEWAY node = legacy_listen + legacy_public_addr (netfory-provider\n\
             #          ws:// clients pull blocks from us) + legacy_public_addr: \"<public IP of THIS server>:4001\" (announced to\n\
             #          Rust peers over iroh; they show us with gateway: true in /api/ntfry/peers). Both must be set.\n\
             #          p2p.iroh enables the Web 4.0 layer\n\
             #          (iroh endpoint + gossip topics for blocks / transactions, GetBlocks RPC); bootstrap = EndpointIds of peers.\n\
             #          Enabled by default with the mainnet PQ bootstrap nodes; iroh.key is created on first start (keep it — it is\n\
             #          the node's EndpointId / api:// address). For another network replace bootstrap or set enabled: false.\n\
             #          Relays (NAT traversal): relay: true uses the NETFORY n1 relays (relay-fsn7.sth.cx, relay-ru1.sth.cx) built in,\n\
             #          relay_n0: false (default) keeps the rate-limited public n0 relays out — they win the latency race and then drop\n\
             #          wallet handshakes; relays: [\"https://…\"] adds your own iroh-relay servers. relay_guard (enabled: true) removes a\n\
             #          non-n1 relay from the map after max_failures (5) handshake timeouts within window_secs (600).\n\
             #          discovery (sthpq address book, enabled: true): nodes gossip signed dial records (EndpointId + public ip:port +\n\
             #          relay) and pull them over RPC / legacy port 4001, so peers are found without n0 DNS. Dead peers are forgotten\n\
             #          after expire_days (30). listen_port: 4004 (default, fixed UDP — OPEN IT in the firewall: stable direct dial\n\
             #          info across restarts, relay-independent) + optional external_addr: \"<public ip>:4004\";\n\
             #          bootstrap entries may pin a direct address: \"<EndpointId>@<ip>:4004\". mainline: true publishes/resolves the\n\
             #          record in the BitTorrent Mainline DHT (BEP-44, as NETFORY clients do; mainline_bootstrap adds your seeders);\n\
             #          n0_dns: true keeps dns.iroh.link as a fallback — set false once the DHT is confirmed to drop n0 entirely.\n\
             # rewards: RESERVED, not used yet — future relay/gateway rewards (block & snapshot distribution).\n\
             #          Not the delegate's reward: block rewards always go to the forging delegate's wallet.\n\
             # delegate: forging module. enabled: true + secrets: [passphrase] (or secrets_file: ./delegates.json, legacy format).\n\
             #          min_quorum_peers (3): the slot is skipped unless that many peers confirm our tip — never forge while isolated.\n\
             #          forge_over_minority (true): if < 1/3 of the peers are one block ahead (a block that did not spread) and it\n\
             #          cannot be pulled from them, forge on our tip from mid-slot instead of skipping the slot.\n\
             #          announce (true): tell the network (signed) that these delegates run on Rust — counted on the metrics page.\n\
             #          Forging happens only when this delegate is in the active top-21 of the round; fees go to its wallet.\n\
             #          pq_secrets: [passphrase] = ML-DSA-44 key(s) registered on chain with `sth-cli pq-register` (Quantum Shield\n\
             #          stage C): from milestone pq.blocks every block is version 1 with a hybrid secp256k1 + ML-DSA signature;\n\
             #          a delegate without its PQ key skips the slot once the grace window (pq.blocksGrace) has closed.\n\
             #          Finality (SHIP-35): the delegate keys also sign finality votes over iroh gossip — nothing to configure.\n\
             #          guard: double-forge guard (enabled: true). A block signed by one of OUR keys that arrives from the network\n\
             #          means the passphrase is loaded on another node (legacy + PQ during the transition): ERROR + alert, and with\n\
             #          mode: yield (default) this node skips that key's slots for `rounds` (2) rounds instead of splitting the\n\
             #          network; mode: alert only reports. Two different blocks at one height by one generator are reported too.\n\
             # mempool: max_size / max_bytes = pool limits. dynamic_fees = fee policy of THIS node only (not consensus, same as the\n\
             #          legacy transactionPool.dynamicFees): enabled: true accepts a core transaction when\n\
             #          fee >= (addon_bytes[type] + wire bytes) × min_fee_pool and relays it from min_fee_broadcast (a transfer\n\
             #          costs ≈ 0.007 STH); enabled: false demands exactly the static fee of the milestone (1 STH per transfer).\n\
             #          legacy_dynamic_fees: false = the legacy Core 3.8.2 peers take only the static fee → the fee advisor marks\n\
             #          cheaper transactions (feeHint in POST /api/transactions, wallet stream mempoolTx, metrics) as PQ-only.\n\
             #          antispam (pool policy, not consensus): max_per_sender / max_bytes_per_sender = pending per address;\n\
             #          peer_tx_per_min = budget per legacy IP / iroh EndpointId (rest of a batch dropped); peer_invalid_per_min\n\
             #          bad signatures / bytes (not nonces) before the peer is banned for ban_secs; replace_by_fee = on a full pool a higher\n\
             #          fee-per-byte evicts the cheapest pending; deny_peers = IPs / EndpointIds always dropped;\n\
             #          deny_wallets = addresses never served (sender or recipient → ERR_DENIED_WALLET, pool only, not consensus);\n\
             #          alert_drops_per_min → alert `spam-wave`. Metrics: mempool.antispam {{dropped, banned[], topSenders[]}}.\n\
             # remote_lists (mainnet only): fetched once at start and merged IN MEMORY (node.yaml is never rewritten, a failed
\
             #          download = a warning): iroh_ids_url → p2p.iroh.bootstrap, deny_wallets_url → mempool.antispam.deny_wallets;
\
             #          duplicates dropped. enabled: false or an empty URL turns it off.
\
             # alerts:  operator notifications (CHAIN STALLED / recovered, fork rollbacks, audit-all drift): telegram_bot_token +\n\
             #          telegram_chat_id and/or webhook_url (POST JSON {{kind,text,at}}); cooldown_secs between repeats of one kind;\n\
             #          node_name = this server's name in every message (default: hostname) — tells nodes apart in one chat.\n\
             {body}"
        )
    }

    /// Reserved reward address (relay / gateway rewards, not implemented yet).
    pub fn reward_address(&self) -> Result<Option<String>> {
        Ok((!self.rewards.reward_address.is_empty()).then(|| self.rewards.reward_address.clone()))
    }
}
