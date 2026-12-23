#![recursion_limit = "256"]
//! Author: TechnoL0g
//!
//! `sth-core` — SmartHoldem relay node core.
//! Rust rewrite of the `@smartholdem/core` data structures, cryptography and state storage.

pub mod alerts;
pub mod antispam;
pub mod api;
pub mod audit_client;
pub mod banner;
pub mod console;
pub mod cli;
pub mod config;
pub mod crypto;
pub mod data_snapshot;
pub mod delegate;
pub mod doctor;
pub mod error;
pub mod genesis;
pub mod intake;
pub mod mem;
pub mod mempool;
pub mod models;
pub mod node;
pub mod newnet;
pub mod nft;
pub mod newnet_wizard;
pub mod node_config;
pub mod node_pool;
pub mod ntp;
pub mod p2p_iroh;
pub mod p2p_legacy;
pub mod remote_lists;
pub mod rules;
pub mod snapshot;
pub mod storage;
pub mod sync;

pub use error::{Error, Result};
pub use models::{Block, Transaction};
