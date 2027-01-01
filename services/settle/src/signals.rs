// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The adapter's operational signals (`F-018` T-018-04, `NFR-11`, `REQ-SA-7`, `REQ-IN-5`,
//! `REQ-SN-2`).
//!
//! Only the adapter touches the settlement layer (guardrail 8), so what `F-018`'s exporter needs
//! from the layer the adapter reads and reports: observation completeness (its cursor's lag
//! behind the finalized inbox, the gaps it recorded, the differences its re-scans raised), the
//! liquidity of the positions that fund settlement (the instance's position per asset, each
//! lane's native balance against the fee floor, the liquidity alerts it holds open), and the
//! layer's block production and finality (the finalized and best heights: the gap between them
//! is a finality stall when blocks still come). Amounts are decimal strings of the layer's
//! integer units: no floating point (`INV-7`).
//!
//! The binary writes them to a file after every step when configured to
//! (`ProcessConfig::signals_file`); the exporter reads that file.

use std::collections::BTreeMap;

use ledger_core::account::Time;
use serde::{Deserialize, Serialize};

use crate::adapter::{Adapter, StepResult};
use crate::chain::Chain;
use crate::late_payment::{self, LatePayment};
use crate::link::Transport;
use crate::store::Store;

/// One lane's fee balance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaneSignal {
    /// The lane's account, hex.
    pub lane: String,
    /// Its native balance at the finalized head.
    pub native: String,
    /// Whether it is under the fee floor.
    pub under_floor: bool,
}

/// The instance's position in one asset.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PositionSignal {
    /// The book's asset.
    pub asset: String,
    /// The position at the finalized head, in the layer's units.
    pub position: String,
    /// The layer's position less the book's, as the adapter works it out on every pass
    /// ([`crate::difference`]); none until the core has stated the book's side.
    #[serde(default)]
    pub difference: Option<String>,
    /// The rings that show: more on the layer than in the book, and less than there was.
    #[serde(default)]
    pub rings: Vec<RingSignal>,
}

/// A ring of a position's difference ([`crate::difference::Ring`]) that still shows.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RingSignal {
    /// `more` or `less`.
    pub direction: String,
    /// Its number, never used again: each ring is an alert of its own.
    pub ring: u64,
    /// The surplus it rang at, or by how much there is less, in minor units.
    pub amount: String,
}

fn rings(w: &crate::difference::AssetWatch, now: u64) -> Vec<RingSignal> {
    let mut out = Vec::new();
    if w.difference() > 0 && w.more_rings > 0 {
        out.push(RingSignal {
            direction: "more".to_owned(),
            ring: w.more_rings,
            amount: w.more.to_string(),
        });
    }
    if w.less_shows(now) {
        out.push(RingSignal {
            direction: "less".to_owned(),
            ring: w.less_rings,
            amount: w.fell.to_string(),
        });
    }
    out
}

/// The adapter's signals at one time. See the module documentation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterSignals {
    /// When they were read.
    pub at: Time,
    /// Whether the adapter serves.
    pub serving: bool,
    /// The instance.
    pub instance: u32,
    /// The finalized height.
    pub finalized: u64,
    /// The best height: with the finalized one, whether blocks come but finality does not.
    /// Zero from an adapter that did not report it.
    #[serde(default)]
    pub best: u64,
    /// The finalized inbox's length.
    pub inbox: u64,
    /// The adapter's cursor: the next inbox position to read.
    pub cursor: u64,
    /// Gaps recorded, ever (`REQ-SA-7`).
    pub gaps: u64,
    /// Open alerts by kind: the part of the key before its first `:` (`position`, `fees`,
    /// `gap`, `incident`, `rescan`, `lane`, `digest`, `refusing`; `deposit-unbacked`, a final
    /// deposit reported without its movement because no transfer paid it, and `deposit-unverified`,
    /// one read from the history endpoint, both of which page).
    pub alerts: BTreeMap<String, u64>,
    /// Since when the oldest check the core has not taken waits
    /// ([`crate::adapter::CHECK_LATER_ALERT`]); `None` if none does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_later_since: Option<Time>,
    /// The late payments no one has confirmed, each named ([`crate::late_payment`]).
    #[serde(default)]
    pub late_payments: Vec<LatePayment>,
    /// Each lane's fee balance.
    pub lanes: Vec<LaneSignal>,
    /// The fee floor.
    pub fee_floor: String,
    /// The instance's position per asset.
    pub positions: Vec<PositionSignal>,
}

impl AdapterSignals {
    /// How far the cursor is behind the finalized inbox.
    pub fn lag(&self) -> u64 {
        self.inbox.saturating_sub(self.cursor)
    }

    /// How many blocks the finalized head is behind the best one.
    pub fn finality_lag(&self) -> u64 {
        self.best.saturating_sub(self.finalized)
    }
}

impl<C: Chain, S: Store, T: Transport> Adapter<C, S, T> {
    /// Read the adapter's signals now (module documentation).
    pub async fn signals(&self, now: Time) -> StepResult<AdapterSignals> {
        let config = self.config();
        let fin = self.chain().finalized().await?;
        let best = self.chain().best().await?;
        let inbox = self
            .chain()
            .instance(&fin, config.instance)
            .await?
            .map_or(0, |i| i.next_seq);
        let cursor = self.store().cursor(config.instance).await?;
        let gaps = self.store().gaps().await?.len() as u64;
        let mut alerts = BTreeMap::new();
        let mut check_later_since = None;
        for a in self.store().alerts().await? {
            if a.cleared_at.is_none() {
                let kind = a.key.split(':').next().unwrap_or_default().to_owned();
                if kind == crate::adapter::CHECK_LATER_ALERT {
                    let since: Time = check_later_since.unwrap_or(a.opened_at);
                    check_later_since = Some(since.min(a.opened_at));
                }
                *alerts.entry(kind).or_insert(0) += 1;
            }
        }
        let mut lanes = Vec::new();
        for l in self.lanes() {
            let native = self.chain().native_balance(&fin, &l.account()).await?;
            lanes.push(LaneSignal {
                lane: hex::encode(l.account()),
                native: native.to_string(),
                under_floor: native < config.fee_floor,
            });
        }
        let watch = crate::difference::load(self.store(), config.instance).await?;
        let mut positions = Vec::new();
        for a in &config.assets {
            let p = self
                .chain()
                .position(&fin, config.instance, &a.chain)
                .await?;
            let d = watch.assets.get(&a.asset).copied().unwrap_or_default();
            positions.push(PositionSignal {
                asset: a.asset.clone(),
                position: p.to_string(),
                difference: watch.known().then(|| d.difference().to_string()),
                rings: rings(&d, now),
            });
        }
        Ok(AdapterSignals {
            at: now,
            serving: self.status().0,
            instance: config.instance,
            finalized: fin.number,
            best: best.number.max(fin.number),
            inbox,
            cursor,
            gaps,
            alerts,
            check_later_since,
            late_payments: late_payment::open(self.store()).await?,
            lanes,
            fee_floor: config.fee_floor.to_string(),
            positions,
        })
    }
}
