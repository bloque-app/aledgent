// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: AGPL-3.0-or-later
//! # shards-host
//!
//! `F-031` (`DEC-22`): the host of the shard Agents, over the decisions, the model and the Agents'
//! transition of the `shards` crate (Apache-2.0 OR MIT, `no_std + alloc`). This crate is the
//! distribution layer and is AGPL-3.0-or-later; nothing permissive depends on it.
//!
//! - [`attest`]: R-03 in the host: the voters' certificates, the relay carrying them, and the
//!   metrics and log lines a failed check raises.
//! - [`host`]: the Agents' host: replicas, private inputs, the relay, the router (ingress's side),
//!   the trial balance and the anchor, over any [`host::Port`].
//! - `native` (feature `native-decide`, `F-034`): native decide, VOS verify: the host commits
//!   each round on its native shard and a worker replays it through the Agent afterwards.
//! - `net` (feature `net`, an experiment): the cross-host relay: shard Agents on several hosts,
//!   every exactly-once stream carried between them over Noise.

pub mod attest;
pub mod host;
#[cfg(feature = "native-decide")]
pub mod native;
#[cfg(feature = "net")]
pub mod net;
