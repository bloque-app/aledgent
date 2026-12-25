// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! # core-ingress
//!
//! The services' side of the core Agent binding (`F-005`). `core-binding` is the Agent's
//! host-independent half and depends on no service; this crate depends on it and on `ingress`
//! (never the reverse), and holds what ties the two together:
//!
//! - [`core`]: ingress's `boundary::Core` over the Agent, with the host's durable log: what
//!   `aledgent-core-host` serves.
//! - [`held`]: the one way to the replica a read is answered from.
//! - [`verified`]: the `verify-genesis` gate of a chainspec book (`T-036-25`).

#![no_std]

extern crate alloc;
extern crate std;

pub mod core;
pub mod held;
pub mod verified;
