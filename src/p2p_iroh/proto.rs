//! Author: TechnoL0g
//!
//! Wire messages of the iroh layer. JSON (same block / transaction schema as the REST API and the
//! legacy core) so browser and Node.js clients can speak it without a protobuf toolchain.

use crate::models::{Block, Transaction};
use serde::{Deserialize, Serialize};

/// Protocol revision; bump on incompatible changes.
pub const VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum GossipMessage {
    /// A freshly forged / received block (full, with transactions).
    Block { block: Block },
    /// Transactions accepted into the sender's mempool.
    Transactions { transactions: Vec<Transaction> },
    /// Legacy peers the sender found healthy (reputation sharing for newcomers) and, for gateway nodes,
    /// the sender's own public legacy address (`ip:4001`).
    Peers {
        peers: Vec<PeerHint>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gateway: Option<String>,
    },
    /// Delegates forging on the sender (a Rust node), each proven by the delegate's own signature.
    Delegates { delegates: Vec<DelegateAnnounce> },
    /// SHIP-35: finality votes of active delegates for `(height, blockId)`.
    Finality { votes: Vec<FinalityVote> },
    /// SHIP-35: proof that one delegate voted for two block ids at one height (verifiable from the two signatures).
    Equivocation { proof: crate::storage::EquivocationProof },
    /// sthpq address book (topic `addrs`): signed dial records of the sender and of fresh peers it knows.
    Addrs { records: Vec<super::addrbook::SignedAddr> },
}

/// SHIP-35 vote: Schnorr signature of the delegate key over `sha256("sth-finality-v1" || height LE || blockId bytes)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FinalityVote {
    pub height: u64,
    pub block_id: String,
    pub public_key: String,
    pub signature: String,
}

/// "Delegate `public_key` forges on Rust node `node` (sth-core `version`)" — signature by the delegate key over
/// `sha256("sth-delegate-announce" || node id bytes || timestamp LE)`, so nobody can claim a delegate they do not hold.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DelegateAnnounce {
    /// EndpointId of the forging node (hex). Gossip `delivered_from` is only the last hop, so a relayed announce must
    /// be verified against this; absent on nodes before 0.25.51 (receivers then fall back to the sender).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    pub public_key: String,
    pub version: String,
    /// Unix seconds; receivers accept ±10 min.
    pub timestamp: u64,
    pub signature: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerHint {
    pub ip: String,
    pub port: u16,
    pub height: u64,
    pub latency_ms: u64,
    pub version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Request {
    GetStatus,
    /// Blocks with height in `(lastBlockHeight, lastBlockHeight + limit]`.
    GetBlocks {
        #[serde(rename = "lastBlockHeight")]
        last_block_height: u64,
        limit: u32,
    },
    /// SHIP-35: the highest finality certificate the peer holds (newcomers catch up on finality without waiting for votes).
    GetFinality,
    /// sthpq address book: up to `limit` fresh signed dial records (older nodes answer `Error: invalid request`).
    GetAddrs { limit: u32 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Response {
    Status {
        version: u32,
        #[serde(rename = "coreVersion")]
        core_version: String,
        nethash: String,
        height: u64,
        id: Option<String>,
        /// 0.29+: light node (history pruned below `prunedBelow`); absent = full node (older nodes are always full).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        light: bool,
        #[serde(default, rename = "prunedBelow", skip_serializing_if = "is_zero")]
        pruned_below: u64,
    },
    Blocks { blocks: Vec<Block> },
    Finality { certificate: Option<crate::storage::FinalityCert> },
    Addrs { records: Vec<super::addrbook::SignedAddr> },
    Error { message: String },
}

fn is_zero(v: &u64) -> bool {
    *v == 0
}

impl GossipMessage {
    pub fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        serde_json::from_slice(bytes).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_light_fields_are_optional_both_ways() {
        let old = r#"{"type":"status","version":1,"coreVersion":"0.28.2","nethash":"ab","height":5,"id":null}"#;
        let Response::Status { light, pruned_below, .. } = serde_json::from_str(old).unwrap() else { panic!() };
        assert_eq!((light, pruned_below), (false, 0), "older nodes are full");
        let full = Response::Status { version: 1, core_version: "x".into(), nethash: "ab".into(), height: 5, id: None, light: false, pruned_below: 0 };
        let wire = serde_json::to_string(&full).unwrap();
        assert!(!wire.contains("light") && !wire.contains("prunedBelow"), "full node wire format unchanged: {wire}");
        let light = Response::Status { version: 1, core_version: "x".into(), nethash: "ab".into(), height: 5, id: None, light: true, pruned_below: 7 };
        let wire = serde_json::to_string(&light).unwrap();
        assert!(wire.contains(r#""light":true"#) && wire.contains(r#""prunedBelow":7"#), "{wire}");
    }
}
