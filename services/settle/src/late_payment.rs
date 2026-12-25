// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Late payments (`INV-11`, `REQ-RC-5`, `REQ-OP-10`): a withdrawal the core shows released, whose
//! payment the settlement layer then records.
//!
//! The release gave the amount back to the account, and the payment left all the same: the book
//! shows value the deployment no longer holds, and it can be spent. The core keeps the record,
//! posts nothing, and raises the incident on its audit trail, which no one reads in time. So the
//! adapter, which reads both the record and the core's answer to it, raises one alert per
//! operation once the record is final, and **nothing clears it but a person**
//! ([`confirm`], `aledgent-settle <config> confirm-late-payment`): it repeats until then.
//!
//! What it names is what a person needs to look it up, and nothing about whose it is: the
//! operation, the asset, the amount, the transaction and its block. No account, no destination.

use ledger_core::account::Time;
use serde::{Deserialize, Serialize};

use crate::store::{Store, StoreResult};

/// The kind of alert a late payment raises: `late-payment:<operation>`. Its detail is the
/// [`LatePayment`] as JSON.
pub const LATE_PAYMENT_ALERT: &str = "late-payment";

/// A payment the layer recorded, final, for an operation the core shows as `state`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatePayment {
    /// The operation.
    pub operation: String,
    /// The state the core shows for it: the amount went back to the account.
    pub state: String,
    /// The book's asset; the layer's, if the adapter does not map it.
    pub asset: String,
    /// What the record says was paid, in the asset's smallest unit.
    pub amount: String,
    /// The hash of the transaction the adapter signed for the operation, hex; empty if it signed
    /// none, so that another key's call paid it.
    pub transaction: String,
    /// The block that wrote the record.
    pub block: u64,
    /// The record's position in the instance's inbox.
    pub position: u64,
}

/// Whether a core that answers `state` for an operation gave its amount back.
pub fn gave_back(state: &str) -> bool {
    matches!(state, "Released" | "Rejected")
}

fn key(operation: &str) -> String {
    format!("{LATE_PAYMENT_ALERT}:{operation}")
}

/// Raise `p` if it is not open already. `true` if it was raised now.
pub async fn raise<S: Store>(store: &S, p: &LatePayment, now: Time) -> StoreResult<bool> {
    let detail = serde_json::to_string(p).unwrap_or_default();
    store.raise(&key(&p.operation), &detail, now).await
}

/// The late payments no one has confirmed.
pub async fn open<S: Store>(store: &S) -> StoreResult<Vec<LatePayment>> {
    let alerts = store.alerts().await?;
    Ok(alerts
        .into_iter()
        .filter(|a| a.cleared_at.is_none())
        .filter(|a| a.key.split(':').next() == Some(LATE_PAYMENT_ALERT))
        // A detail that does not read is still an open alert: named by its key, never dropped.
        .map(|a| {
            serde_json::from_str(&a.detail).unwrap_or_else(|_| LatePayment {
                operation: a.key[LATE_PAYMENT_ALERT.len() + 1..].to_owned(),
                state: String::new(),
                asset: String::new(),
                amount: String::new(),
                transaction: String::new(),
                block: 0,
                position: 0,
            })
        })
        .collect())
}

/// `by` confirms the late payment of `operation`: it stops repeating, and the alert keeps who
/// confirmed it and when. `false` if none is open for it.
pub async fn confirm<S: Store>(
    store: &S,
    operation: &str,
    by: &str,
    now: Time,
) -> StoreResult<bool> {
    store.confirm(&key(operation), by, now).await
}
