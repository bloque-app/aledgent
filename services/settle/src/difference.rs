// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! What the adapter keeps of its comparisons of the book with the settlement layer
//! (`REQ-PR-5`, `AC-J3.1`, `AC-J3.2`, `NFR-9`).
//!
//! The book records every comparison that differs and every one that is a checkpoint's.
//! So the adapter asks for one of those at most once every [`EVERY`], which is then the comparison
//! of every checkpoint that waits: a checkpoint waits that long at most, whatever else was recorded.
//! A difference that is new does not wait for it, at most once in [`DAY`], so that the operator's
//! comparison, made at the cut last reported, sees it too. That is [`MOST_A_DAY`] in all. A
//! comparison that will record nothing is asked for as the layer moves; one that did all the same
//! counts, and only the one every [`EVERY`] is then asked for.
//!
//! Meanwhile the adapter works the difference out itself on every pass: the layer's position less
//! the book's as the core last stated it, moved by what the core has settled since. The figure is
//! exported with its sign, and it rings ([`AssetWatch`]) without regard to those limits:
//!
//! - **more** on the layer than in the book: when it appears, when it at least doubles, and every
//!   [`GREW`] if it grew;
//! - **less** than at the last pass, by any amount and whatever is left: every time. A surplus is
//!   no cover for what goes missing under it.
//!
//! Kept in the adapter's store, as one report row that is written over: a restart neither starts
//! an interval again, nor the day's count, nor forgets a comparison whose answer never came.

use std::collections::BTreeMap;

use ingress::settlement::ComparisonBody;
use ledger_core::account::Time;
use serde::{Deserialize, Serialize};

use crate::store::{ReportRow, Store, StoreResult};

/// The least time between two regular comparisons the core records: twelve hours.
pub const EVERY: Time = 12 * 60 * 60 * 1_000;

/// How long after a surplus last rang it rings again if it grew: six hours.
pub const GREW: Time = 6 * 60 * 60 * 1_000;

/// The span [`MOST_A_DAY`] counts in.
pub const DAY: Time = 24 * 60 * 60 * 1_000;

/// The comparisons the core is made to record in any [`DAY`]: two that are [`Slot::Regular`] and one
/// that is not. With as many recorded, only a regular one is asked for.
pub const MOST_A_DAY: usize = 3;

/// The kind of the report row the watch is kept in.
pub const KIND: &str = "difference";

/// A signed amount in minor units, kept as its decimal string (`INV-7`).
mod decimal {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &i128, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&v.to_string())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<i128, D::Error> {
        String::deserialize(d)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// Why an asset's alert rings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ring {
    /// The layer holds more than the book says, and it is new, doubled, or grew for long.
    More,
    /// The layer holds less, against the book, than at the last pass.
    Less,
}

/// One asset's two sides, and its alert's rings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetWatch {
    /// What the book records as held on the layer: as the core last stated it, moved by what it
    /// settled since.
    #[serde(with = "decimal")]
    pub book: i128,
    /// What the layer holds, at the last pass.
    #[serde(with = "decimal")]
    pub layer: i128,
    /// The difference at the last pass.
    #[serde(with = "decimal")]
    pub last: i128,
    /// The surplus that [`Ring::More`] is measured from: the one it last rang at, or what is left
    /// of it; zero with none.
    #[serde(with = "decimal")]
    pub more: i128,
    /// How often [`Ring::More`] rang, and when last.
    pub more_rings: u64,
    /// See [`AssetWatch::more_rings`].
    pub more_at: Option<Time>,
    /// How much less it was when [`Ring::Less`] last rang.
    #[serde(with = "decimal")]
    pub fell: i128,
    /// How often [`Ring::Less`] rang, and when last.
    pub less_rings: u64,
    /// See [`AssetWatch::less_rings`].
    pub less_at: Option<Time>,
}

impl AssetWatch {
    /// The layer's position less the book's.
    pub fn difference(&self) -> i128 {
        self.layer.saturating_sub(self.book)
    }

    /// Whether [`Ring::Less`] still shows: while the layer holds less than the book says, and for
    /// a [`DAY`] after it last rang, whatever the figure came back to.
    pub fn less_shows(&self, now: Time) -> bool {
        self.less_rings > 0
            && (self.difference() < 0
                || self.less_at.is_some_and(|at| now < at.saturating_add(DAY)))
    }

    /// The difference as it is now, against the last pass's.
    fn pass(&mut self, now: Time) -> Option<Ring> {
        let d = self.difference();
        let before = std::mem::replace(&mut self.last, d);
        if d < before {
            self.more = self.more.min(d).max(0);
            self.fell = before.saturating_sub(d);
            self.less_rings = self.less_rings.saturating_add(1);
            self.less_at = Some(now);
            return Some(Ring::Less);
        }
        if d <= 0 {
            self.more = 0;
            return None;
        }
        let long = self.more_at.is_none_or(|at| now >= at.saturating_add(GREW));
        if self.more > 0 && d < self.more.saturating_mul(2) && !(long && d > self.more) {
            return None;
        }
        self.more = d;
        self.more_rings = self.more_rings.saturating_add(1);
        self.more_at = Some(now);
        Some(Ring::More)
    }
}

/// Which of the limits a comparison is asked for under.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Slot {
    /// It should record nothing: no checkpoint waits, and nothing differs here.
    Free,
    /// The one every [`EVERY`], for the checkpoints that wait and for what differs.
    Regular,
    /// A new difference, at once.
    Immediate,
}

/// A comparison sent whose answer is not recorded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asked {
    /// Its client key: it is asked again under the same, never as a new one.
    pub key: String,
    /// What it was asked under.
    pub slot: Slot,
}

/// The adapter's record of the comparisons. See the module documentation.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Watch {
    /// The comparison whose answer is not recorded, if any.
    pub asked: Option<Asked>,
    /// What the core settled since it was asked, by asset: its answer does not count it.
    pub since: BTreeMap<String, String>,
    /// When the core last recorded one asked for as [`Slot::Regular`].
    pub regular_at: Option<Time>,
    /// When it last recorded any other.
    pub immediate_at: Option<Time>,
    /// When it recorded each, in the last [`DAY`].
    pub recorded: Vec<Time>,
    /// Whether the last one answered differed.
    pub differed: bool,
    /// The inbox position the book's side is worked out to; none until the core first answers.
    pub next_seq: Option<u64>,
    /// Each asset.
    pub assets: BTreeMap<String, AssetWatch>,
}

fn free(at: Option<Time>, every: Time, now: Time) -> bool {
    at.is_none_or(|at| now >= at.saturating_add(every))
}

impl Watch {
    /// Whether the core has stated the book's side, so that the difference is known here.
    pub fn known(&self) -> bool {
        self.next_seq.is_some()
    }

    /// Whether a comparison may be asked for now, and under which limit. `due` if a checkpoint
    /// waits for one; `changed` if the layer is not as at the last one answered.
    pub fn may_ask(&self, due: bool, changed: bool, now: Time) -> Option<Slot> {
        if !(due || changed) {
            return None;
        }
        let differs = self.assets.values().any(|a| a.difference() != 0);
        // Before the day's count: nothing else may make a checkpoint wait longer than [`EVERY`].
        if (due || differs) && free(self.regular_at, EVERY, now) {
            return Some(Slot::Regular);
        }
        let day = now.saturating_sub(DAY);
        if self.recorded.iter().filter(|at| **at > day).count() >= MOST_A_DAY {
            return None;
        }
        if !due && !differs {
            return Some(Slot::Free);
        }
        (differs && !self.differed && free(self.immediate_at, DAY, now)).then_some(Slot::Immediate)
    }

    /// A comparison is about to be sent.
    pub fn asks(&mut self, key: &str, slot: Slot) {
        self.asked = Some(Asked {
            key: key.to_owned(),
            slot,
        });
        self.since.clear();
    }

    /// The core's answer to the comparison asked for: the book's side as it states it. What it
    /// recorded counts, whatever it was asked under.
    pub fn answered(&mut self, c: &ComparisonBody, now: Time) {
        let slot = self.asked.take().map(|a| a.slot);
        if c.differs || !c.anchors.is_empty() {
            let day = now.saturating_sub(DAY);
            self.recorded.retain(|at| *at > day);
            self.recorded.push(now);
            if slot == Some(Slot::Regular) {
                self.regular_at = Some(now);
            } else {
                self.immediate_at = Some(now);
            }
        }
        self.differed = c.differs;
        self.next_seq = Some(self.next_seq.map_or(c.cut, |n| n.max(c.cut)));
        for a in self.assets.values_mut() {
            a.book = 0;
        }
        for r in &c.rows {
            if let Ok(book) = r.book.parse() {
                self.assets.entry(r.asset.clone()).or_default().book = book;
            }
        }
        for (asset, by) in std::mem::take(&mut self.since) {
            let a = self.assets.entry(asset).or_default();
            a.book = a.book.saturating_add(by.parse().unwrap_or(0));
        }
    }

    /// The core settled the entry at `seq`, which moved the book's side of `asset` by `by`.
    pub fn settled(&mut self, seq: u64, asset: &str, by: i128) {
        if self.next_seq.is_none_or(|n| seq < n) {
            return;
        }
        self.next_seq = Some(seq + 1);
        let a = self.assets.entry(asset.to_owned()).or_default();
        a.book = a.book.saturating_add(by);
        if self.asked.is_some() {
            let s = self.since.entry(asset.to_owned()).or_default();
            *s = s.parse().unwrap_or(0_i128).saturating_add(by).to_string();
        }
    }

    /// The layer's positions at this pass. Returns the assets whose alert rings; none until the
    /// book's side is known.
    pub fn seen(&mut self, layer: &[(String, u64)], now: Time) -> Vec<(String, Ring)> {
        if !self.known() {
            return Vec::new();
        }
        let mut rings = Vec::new();
        for (asset, held) in layer {
            let a = self.assets.entry(asset.clone()).or_default();
            a.layer = i128::from(*held);
            if let Some(r) = a.pass(now) {
                rings.push((asset.clone(), r));
            }
        }
        rings
    }
}

fn key(instance: u32) -> String {
    format!("settle/difference/{instance}")
}

/// The watch of `instance`, as kept; the default if none is.
pub async fn load<S: Store>(store: &S, instance: u32) -> StoreResult<Watch> {
    match store.report(&key(instance)).await? {
        None => Ok(Watch::default()),
        Some(r) => serde_json::from_value(r.body).map_err(|e| {
            crate::store::StoreError::Backend(format!("the difference's record did not parse: {e}"))
        }),
    }
}

/// Keep `watch`, over the one before.
pub async fn save<S: Store>(store: &S, instance: u32, watch: &Watch, now: Time) -> StoreResult<()> {
    store
        .put_report(&ReportRow {
            key: key(instance),
            kind: KIND.to_owned(),
            body: serde_json::to_value(watch).unwrap_or_default(),
            verdict: Some("kept".to_owned()),
            sent_at: now,
            answered_at: Some(now),
        })
        .await
}
