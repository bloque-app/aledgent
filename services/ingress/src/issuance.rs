// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Issuance limits and refused issues and redemptions (`T-018-16`, `REQ-AU-2`, `REQ-AU-10`,
//! `NFR-11`): what the signals say about both, from ingress's own log. No core host changes.
//!
//! **The day's use.** The limits read are those of `grant_issuance` that are live: not revoked by
//! `revoke_issuance` or `revoke_authority`, and not expired. Each limit has a share of its own:
//! everything its principal moved in its asset, over the limit's own operations, inside its own
//! window (fixed, from `floor(now / length) * length`), at the time the core charged it. A limit
//! naming `issue` and `redeem` thus adds both, as the core's one counter does. The core charges
//! one grant of those that fit, and which is not followed here: every limit counts the movement,
//! so a figure may read high and never low. The signals carry, per operation and asset, only the
//! highest share, never whose it is. While the log is not read to its head, a row cannot be read
//! or the store does not answer, there is **no** count, never a zero.
//!
//! **Limits not read.** Every other issuance grant (of `grant_authority`, so every narrowed one,
//! and of the chainspec: [`Founding`]) has no figure. Those that are live are counted, so that
//! they sound; their ids are logged and leave in no signal. A grant is live while neither it nor
//! any grant above it is revoked or expired. A narrowed grant's charges count against every limit
//! above it, so one that stopped is still counted while a live limit above it is in the window it
//! stopped in. A chainspec whose grants cannot be read is said to be unknown, never none.
//!
//! **Refusals.** Every final refusal of an `issue` or a `redeem` is kept until a person confirms
//! it ([`confirm`]); time, a restart or a later success closes none. `ERR-DecisionUnavailable` in
//! a reply says the answer is not known, and keeps nothing by itself.
//!
//! - A refusal the core gave is found by scanning the log, from a position kept in the store, so a
//!   crash loses none. One row, one entry.
//! - A refusal ingress gave without logging a row is written at the door, one open entry per
//!   principal, request and code; with no authenticated principal, one per operation and code. One
//!   that cannot be written is held in memory, and there is no count until it is.
//! - A request that was never logged and never refused (the store failed, or the caller hung up)
//!   is remembered in memory; [`UNANSWERED`] later, if the log still holds no row for it, it is
//!   kept as `ERR-DecisionUnavailable`. A restart within that time forgets it.
//!
//! An entry names the operation, the asset, the amount and the code: never an account, a
//! principal, a client key or anything a caller wrote that does not read as an asset or an amount.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use ledger_core::account::Time;
use ledger_core::asset::AssetId;
use ledger_core::authority::MAX_CHAIN;
use ledger_core::lifecycle::keys::Surface;
use ledger_core::refusal::Refusal;
use sha2::{Digest, Sha256};
use tokio::time::{Instant, timeout, timeout_at};

use crate::boundary::{CoreReply, Outcome};
use crate::query::{IssuanceDayBody, IssuanceRefusalBody, IssuanceRefusalsBody};
use crate::store::{
    CommandRow, NewRefusal, OpenRefusal, OperatorRow, Store, party_domain, principal_domain,
};
use crate::walk::{Step, Walk, deadline};
use crate::wire::{
    CommandBody, GrantBody, GrantKindBody, OperationKindBody, OperatorCommand, SubjectBody,
};

/// How long a request that was neither logged nor refused is waited for.
pub const UNANSWERED: Time = 600_000;
/// The open refusals the signals list: the oldest ones.
pub const LISTED: u64 = 50;
/// The refusals held in memory while they cannot be written.
pub const MAX_PENDING: usize = 1_000;
/// The requests remembered while they are neither logged nor refused.
pub const MAX_TRACKED: usize = 10_000;
/// How long one write of a refusal may take before it is left for later.
const WRITE_WAIT: Duration = Duration::from_secs(2);
/// The end of a read's time, kept for listing the open refusals: a long catch-up does not hide the
/// ones already kept.
const LIST_SHARE: Duration = Duration::from_millis(500);
const DAY: Time = 86_400_000;
/// The rows of the log one query covers: grants are few, issues and redemptions are not.
const GRANT_SPAN: u64 = 100_000;
const COMMAND_SPAN: u64 = 10_000;

/// The operation's name, as a request and an entry carry it.
pub const ISSUE: &str = "issue";
/// The other one.
pub const REDEEM: &str = "redeem";

/// A row that cannot be read.
#[derive(Debug)]
struct Unreadable;

/// The asset and amount a request named, kept only when they read as such: what a caller wrote is
/// never kept as it came.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Named {
    /// The asset, or empty.
    pub asset: String,
    /// The amount in minor units, or empty.
    pub amount: String,
}

fn asset_of(v: &serde_json::Value) -> Option<String> {
    Some(AssetId::parse(v.as_str()?).ok()?.as_str().to_owned())
}

fn amount_of(v: &serde_json::Value) -> Option<u64> {
    let s = v.as_str()?;
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

impl Named {
    /// What a request's body names.
    pub fn of(bytes: &[u8]) -> Named {
        let body: serde_json::Value = serde_json::from_slice(bytes).unwrap_or_default();
        Named::of_body(&body)
    }

    fn of_body(body: &serde_json::Value) -> Named {
        Named {
            asset: asset_of(&body["asset"]).unwrap_or_default(),
            amount: amount_of(&body["amount"]).map_or_else(String::new, |n| n.to_string()),
        }
    }
}

/// The operation of a logged command, if it is one of the two, with its body.
fn movement(body: &[u8]) -> Result<Option<(&'static str, serde_json::Value)>, Unreadable> {
    let body: serde_json::Value = serde_json::from_slice(body).map_err(|_| Unreadable)?;
    let operation = match body["command"].as_str() {
        Some(ISSUE) => ISSUE,
        Some(REDEEM) => REDEEM,
        _ => return Ok(None),
    };
    Ok(Some((operation, body)))
}

fn outcome(reply: &[u8]) -> Result<Outcome, Unreadable> {
    serde_json::from_slice::<CoreReply>(reply)
        .map(|r| r.outcome)
        .map_err(|_| Unreadable)
}

fn unreadable(seq: u64) {
    tracing::error!(
        seq,
        "a command in the log cannot be read for the issuance signals"
    );
}

// --- the grants ---

/// What says how long a grant lasts and what it narrows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Link {
    /// The grant it narrows.
    pub parent: Option<String>,
    /// When it stops working, if ever.
    pub expires: Option<Time>,
    /// The length of its window.
    pub window: Option<Time>,
}

/// The issuance grants the book was founded with, which the log never holds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Founding {
    /// All of them, by grant id; none for a book founded on no chainspec.
    Grants(Arc<BTreeMap<String, Link>>),
    /// How many there are cannot be told, and why.
    Unknown(String),
}

impl Default for Founding {
    fn default() -> Founding {
        Founding::Grants(Arc::default())
    }
}

/// A grant of `grant_issuance` that bounds what may be issued or redeemed in a window: the only
/// kind a figure is made for.
#[derive(Clone, Debug)]
struct Limit {
    principal: String,
    operations: Vec<&'static str>,
    asset: String,
    limit: u64,
    length: u64,
}

#[derive(Clone, Debug)]
struct Given {
    link: Link,
    /// Absent: the grant is not read.
    limit: Option<Limit>,
}

#[derive(Debug, Default)]
struct Grants {
    settled: u64,
    given: BTreeMap<String, Given>,
    /// Each revoked grant, and when it was first known to be.
    revoked: BTreeMap<String, Time>,
    /// The live grants not read that the log last named.
    told: BTreeSet<String>,
    told_unknown: bool,
}

/// The limit of a `grant_issuance` command, if it bounds a window of an asset.
fn limit_of(grant: GrantBody) -> Result<Option<(Link, Limit)>, Unreadable> {
    // One without a window bounds no day. The core makes none.
    let (Some(window), SubjectBody::Asset(asset)) = (grant.per_window, grant.subject) else {
        return Ok(None);
    };
    let operations = [
        (OperationKindBody::Issue, ISSUE),
        (OperationKindBody::Redeem, REDEEM),
    ]
    .into_iter()
    .filter(|(kind, _)| grant.ops.contains(kind))
    .map(|(_, name)| name)
    .collect();
    let limit = Limit {
        principal: grant.principal,
        operations,
        asset: AssetId::parse(&asset)
            .map_err(|_| Unreadable)?
            .as_str()
            .to_owned(),
        limit: window.limit.parse().map_err(|_| Unreadable)?,
        length: window.length,
    };
    if limit.limit == 0 || limit.length == 0 {
        return Err(Unreadable);
    }
    let link = Link {
        parent: grant.parent,
        expires: grant.expires,
        window: Some(limit.length),
    };
    Ok(Some((link, limit)))
}

impl Grants {
    fn take(&mut self, row: &OperatorRow) -> Result<(), Unreadable> {
        let Some((reply, at)) = &row.decided else {
            return Ok(());
        };
        let body: serde_json::Value = serde_json::from_slice(&row.body).map_err(|_| Unreadable)?;
        let issuance = match body["command"].as_str() {
            Some("operator") => body["op"] == "grant_issuance" || body["op"] == "revoke_issuance",
            Some("grant_authority") => body["kind"] == "issuance",
            Some("revoke_authority") => true,
            _ => false,
        };
        if !issuance {
            return Ok(());
        }
        let Outcome::Decided { result, .. } = outcome(reply)? else {
            return Ok(());
        };
        match serde_json::from_value(body).map_err(|_| Unreadable)? {
            CommandBody::Operator(OperatorCommand::GrantIssuance(g)) => {
                if let Some((link, limit)) = limit_of(g.grant)? {
                    let given = Given {
                        link,
                        limit: Some(limit),
                    };
                    self.given.insert(result.grant.ok_or(Unreadable)?, given);
                }
            }
            CommandBody::GrantAuthority(g) if g.kind == GrantKindBody::Issuance => {
                let link = Link {
                    parent: g.parent,
                    expires: g.expires,
                    window: g.per_window.map(|w| w.length).filter(|l| *l > 0),
                };
                let given = Given { link, limit: None };
                self.given.insert(result.grant.ok_or(Unreadable)?, given);
            }
            CommandBody::Operator(OperatorCommand::RevokeIssuance { grant, .. }) => {
                self.revoke(grant, *at);
            }
            CommandBody::RevokeAuthority(r) => self.revoke(r.grant, *at),
            _ => {}
        }
        Ok(())
    }

    /// The time the reply was stored, which is not before the core revoked it: a stop read late
    /// is counted longer.
    fn revoke(&mut self, grant: String, at: Time) {
        let first = self.revoked.entry(grant).or_insert(at);
        *first = (*first).min(at);
    }

    async fn read<S: Store>(&mut self, store: &S, head: u64, deadline: Instant) -> Option<()> {
        if head < self.settled {
            self.settled = 0;
            self.given.clear();
            self.revoked.clear();
        }
        let mut walk = Walk::new(self.settled, head, GRANT_SPAN, deadline);
        loop {
            let (at, to) = match walk.step() {
                Step::Read(at, to) => (at, to),
                Step::Done => return Some(()),
                Step::Late => return None,
            };
            for row in store.issuance_grant_rows(at, to).await.ok()? {
                if row.decided.is_none() {
                    walk.again(row.seq);
                }
                if self.take(&row).is_err() {
                    unreadable(row.seq);
                    return None;
                }
            }
            self.settled = self.settled.max(walk.passed(to));
        }
    }

    fn link<'a>(&'a self, founding: &'a BTreeMap<String, Link>, id: &str) -> Option<&'a Link> {
        self.given
            .get(id)
            .map(|g| &g.link)
            .or_else(|| founding.get(id))
    }

    /// The grants above `id`, the nearest first.
    fn above<'a>(
        &'a self,
        founding: &'a BTreeMap<String, Link>,
        id: &'a str,
    ) -> impl Iterator<Item = &'a str> {
        let parent = move |id: &str| self.link(founding, id)?.parent.as_deref();
        std::iter::successors(parent(id), move |id| parent(id)).take(MAX_CHAIN)
    }

    /// When the chain of `id` first stopped, by a revocation or an expiry; `None` while it is live.
    fn stopped(&self, founding: &BTreeMap<String, Link>, id: &str, now: Time) -> Option<Time> {
        std::iter::once(id)
            .chain(self.above(founding, id))
            .flat_map(|id| {
                let expired = self
                    .link(founding, id)
                    .and_then(|l| l.expires)
                    .filter(|t| now >= *t);
                [self.revoked.get(id).copied(), expired]
            })
            .flatten()
            .min()
    }

    /// The grants not read that are to be counted: the live ones, and the stopped ones whose
    /// charges a live limit above them still holds.
    fn unread(&self, founding: &BTreeMap<String, Link>, now: Time) -> BTreeSet<String> {
        let read = self.given.iter().filter(|(_, g)| g.limit.is_none());
        read.map(|(id, _)| id)
            .chain(founding.keys())
            .filter(|id| match self.stopped(founding, id, now) {
                None => true,
                Some(stop) => self.above(founding, id).any(|a| {
                    self.stopped(founding, a, now).is_none()
                        && self
                            .link(founding, a)
                            .and_then(|l| l.window)
                            .is_some_and(|w| stop / w >= now / w)
                }),
            })
            .cloned()
            .collect()
    }

    /// The limits a figure is made for.
    fn readable(&self, founding: &BTreeMap<String, Link>, now: Time) -> Vec<&Limit> {
        self.given
            .iter()
            .filter(|(id, _)| self.stopped(founding, id, now).is_none())
            .filter_map(|(_, g)| g.limit.as_ref())
            .collect()
    }

    /// Name the grants not read in the log, when they are others than last named.
    fn tell(&mut self, unread: BTreeSet<String>) {
        if unread == self.told {
            return;
        }
        if unread.is_empty() {
            tracing::info!("every live issuance limit is watched");
        } else {
            let grants = unread.iter().map(String::as_str).collect::<Vec<_>>();
            tracing::warn!(
                grants = %grants.join(" "),
                "issuance limits are live and not watched"
            );
        }
        self.told = unread;
    }
}

// --- what was moved ---

#[derive(Debug)]
struct Moved {
    principal: String,
    operation: &'static str,
    asset: String,
    amount: u64,
    /// When the core charged it.
    at: Time,
}

/// The decided issues and redemptions of the windows now running.
#[derive(Debug, Default)]
struct Charges {
    /// Everything charged from this time on is held, once the walk is done.
    covered: Time,
    /// How far back the search for where to start has got.
    probe: Option<u64>,
    settled: Option<u64>,
    moved: BTreeMap<u64, Moved>,
}

impl Charges {
    fn take(&mut self, row: &CommandRow) -> Result<bool, Unreadable> {
        let Some((operation, body)) = movement(&row.body)? else {
            return Ok(false);
        };
        let Some((reply, _)) = &row.decided else {
            return Ok(true);
        };
        if let Outcome::Decided { .. } = outcome(reply)? {
            self.moved.insert(
                row.seq,
                Moved {
                    principal: row.principal.clone(),
                    operation,
                    asset: asset_of(&body["asset"]).ok_or(Unreadable)?,
                    amount: amount_of(&body["amount"]).ok_or(Unreadable)?,
                    at: row.forwarded_at.unwrap_or(row.received_at),
                },
            );
        }
        Ok(false)
    }

    /// Hold every charge from `start`, the earliest window start now, on.
    async fn read<S: Store>(
        &mut self,
        store: &S,
        head: u64,
        start: Time,
        deadline: Instant,
    ) -> Option<()> {
        // A longer window than any before, or a shorter log: read again from the start.
        if start < self.covered || self.settled.is_some_and(|s| head < s) {
            *self = Charges::default();
        }
        self.covered = start;
        let mut settled = match self.settled {
            Some(s) => s,
            None => {
                // No index is on time: walk back from the head until the rows were logged a day
                // before the window began, since a row is charged when it is forwarded.
                let bound = start.saturating_sub(DAY);
                let mut at = self.probe.map_or(head, |p| p.min(head));
                loop {
                    if at == 0 {
                        break 0;
                    }
                    // Kept before the wait, which the deadline may end.
                    self.probe = Some(at);
                    if Instant::now() >= deadline {
                        return None;
                    }
                    let from = at.saturating_sub(COMMAND_SPAN);
                    let rows = store.command_rows(from, at).await.ok()?;
                    if rows.iter().any(|r| r.received_at < bound) {
                        break from;
                    }
                    at = from;
                }
            }
        };
        self.settled = Some(settled);
        let mut walk = Walk::new(settled, head, COMMAND_SPAN, deadline);
        loop {
            let (at, to) = match walk.step() {
                Step::Read(at, to) => (at, to),
                Step::Done => break,
                Step::Late => return None,
            };
            for row in store.command_rows(at, to).await.ok()? {
                match self.take(&row) {
                    Ok(false) => {}
                    Ok(true) => walk.again(row.seq),
                    Err(Unreadable) => {
                        unreadable(row.seq);
                        return None;
                    }
                }
            }
            settled = settled.max(walk.passed(to));
            self.settled = Some(settled);
        }
        self.moved.retain(|_, m| m.at >= start);
        Some(())
    }
}

/// What each principal moved in each asset: when, by which operation, and how much.
type Charged<'a> = BTreeMap<(&'a str, &'a str), Vec<(Time, &'static str, u64)>>;

/// Per operation and asset, the highest share any limit has used.
fn highest(limits: &[&Limit], charges: &Charges, now: Time) -> Box<[IssuanceDayBody]> {
    let mut used = Charged::new();
    for m in charges.moved.values() {
        used.entry((&m.principal, &m.asset))
            .or_default()
            .push((m.at, m.operation, m.amount));
    }
    let mut out: BTreeMap<(&str, &str), (u64, u64)> = BTreeMap::new();
    for l in limits {
        let start = now / l.length * l.length;
        let total: u128 = used
            .get(&(l.principal.as_str(), l.asset.as_str()))
            .into_iter()
            .flatten()
            .filter(|(at, operation, _)| *at >= start && l.operations.contains(operation))
            .map(|(_, _, amount)| u128::from(*amount))
            .sum();
        // Whole, rounded down: 79.99% is 79.
        let percent = u64::try_from(total * 100 / u128::from(l.limit)).unwrap_or(u64::MAX);
        for operation in &l.operations {
            let at = out
                .entry((operation, &l.asset))
                .or_insert((percent, l.limit));
            if percent > at.0 || (percent == at.0 && l.limit < at.1) {
                *at = (percent, l.limit);
            }
        }
    }
    out.into_iter()
        .map(
            |((operation, asset), (used_percent, limit))| IssuanceDayBody {
                operation: operation.to_owned(),
                asset: asset.to_owned(),
                used_percent,
                limit: limit.to_string(),
            },
        )
        .collect()
}

// --- the refusals ---

/// The scan of the log for the core's refusals. `Some` when it read to the head and every row.
async fn scan<S: Store>(store: &S, deadline: Instant) -> Option<()> {
    let from = store.refusal_scan().await.ok()?;
    let head = store.log_head().await.ok()?;
    if head < from {
        store.set_refusal_scan(head, head).await.ok()?;
    }
    let mut settled = from.min(head);
    let mut walk = Walk::new(settled, head, COMMAND_SPAN, deadline);
    let mut whole = true;
    loop {
        let (at, to) = match walk.step() {
            Step::Read(at, to) => (at, to),
            Step::Done => break,
            Step::Late => return None,
        };
        for row in store.command_rows(at, to).await.ok()? {
            match refused_by_the_core(&row) {
                Ok(Scanned::Refused(r)) => store.add_refusal(&r).await.ok()?,
                Ok(Scanned::Open) => walk.again(row.seq),
                Ok(Scanned::Nothing) => {}
                // Kept in view, and the others still found.
                Err(Unreadable) => {
                    unreadable(row.seq);
                    walk.again(row.seq);
                    whole = false;
                }
            }
        }
        let next = walk.passed(to);
        if next > settled {
            settled = next;
            store.set_refusal_scan(settled, head).await.ok()?;
        }
    }
    whole.then_some(())
}

enum Scanned {
    Nothing,
    Open,
    Refused(NewRefusal),
}

fn refused_by_the_core(row: &CommandRow) -> Result<Scanned, Unreadable> {
    let Some((operation, body)) = movement(&row.body)? else {
        return Ok(Scanned::Nothing);
    };
    let Some((reply, at)) = &row.decided else {
        return Ok(Scanned::Open);
    };
    let Outcome::Refused { error, .. } = outcome(reply)? else {
        return Ok(Scanned::Nothing);
    };
    let named = Named::of_body(&body);
    Ok(Scanned::Refused(NewRefusal {
        op_ref: Some(row.op_ref),
        door_key: None,
        operation: operation.to_owned(),
        asset: named.asset,
        amount: named.amount,
        code: error.code().to_owned(),
        refused_at: *at,
    }))
}

fn digest(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    for p in parts {
        h.update((p.len() as u64).to_be_bytes());
        h.update(p);
    }
    h.finalize().into()
}

/// The entry of a refusal given without a row. `request` is the principal and the request's body;
/// without one there is one entry per operation and code, which names nothing a stranger wrote.
pub fn door_refusal(
    operation: &'static str,
    request: Option<(&str, &[u8])>,
    named: Named,
    code: Refusal,
    at: Time,
) -> NewRefusal {
    let code = code.code();
    let (door_key, named) = match request {
        Some((principal, body)) => (
            digest(&[
                b"request",
                principal.as_bytes(),
                operation.as_bytes(),
                &Sha256::digest(body),
                code.as_bytes(),
            ]),
            named,
        ),
        None => (
            digest(&[b"nobody", operation.as_bytes(), code.as_bytes()]),
            Named::default(),
        ),
    };
    NewRefusal {
        op_ref: None,
        door_key: Some(door_key),
        operation: operation.to_owned(),
        asset: named.asset,
        amount: named.amount,
        code: code.to_owned(),
        refused_at: at,
    }
}

/// A request that was prepared and is not yet logged or refused: what names it in the log.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Asked {
    /// Who sent it.
    pub principal: String,
    /// Its client key.
    pub client_key: String,
    /// The digest of its semantic identity.
    pub body_digest: [u8; 32],
}

#[derive(Clone, Debug)]
struct Waiting {
    operation: &'static str,
    named: Named,
    since: Time,
}

#[derive(Debug, Default)]
struct Held {
    /// Refusals not yet written.
    pending: Vec<NewRefusal>,
    /// Requests neither logged nor refused.
    waiting: BTreeMap<Asked, Waiting>,
}

/// What the signals say of the issuance limits.
#[derive(Clone, Debug, Default)]
pub struct DayCount {
    /// The highest share used, per operation and asset; `None` when it cannot be told.
    pub day: Option<Box<[IssuanceDayBody]>>,
    /// The live limits with no figure; `None` when it cannot be told how many.
    pub unread: Option<u64>,
    /// The chainspec's grants cannot be read.
    pub founding_unknown: bool,
}

/// One replica's view of the issuance signals ([module documentation](self)).
#[derive(Debug, Default)]
pub struct Issuance {
    founding: Founding,
    day: tokio::sync::Mutex<(Grants, Charges)>,
    /// One scan of the log for refusals at a time.
    scanning: tokio::sync::Mutex<()>,
    held: Mutex<Held>,
    /// Something could not be held: there is no count of refusals until the restart.
    lost: AtomicBool,
}

impl Issuance {
    fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A view over a book founded with `founding`.
    pub fn new(founding: Founding) -> Issuance {
        Issuance {
            founding,
            ..Issuance::default()
        }
    }

    /// The day's use at `now` (`None` when it cannot be told).
    pub async fn day<S: Store>(&self, store: &S, now: Time) -> Option<Box<[IssuanceDayBody]>> {
        self.count(store, now).await.day
    }

    /// The day's use and the limits not read, at `now`.
    pub async fn count<S: Store>(&self, store: &S, now: Time) -> DayCount {
        self.count_by(store, now, deadline()).await
    }

    /// [`Issuance::count`], answered by `deadline`: what is not done by then has no count. What
    /// was read is kept for the next.
    pub(crate) async fn count_by<S: Store>(
        &self,
        store: &S,
        now: Time,
        deadline: Instant,
    ) -> DayCount {
        let mut count = DayCount {
            founding_unknown: matches!(self.founding, Founding::Unknown(_)),
            ..DayCount::default()
        };
        // What is done before the deadline stays done: the limits not read do not wait for the
        // day's use.
        let _ = timeout_at(deadline, self.fill(store, now, deadline, &mut count)).await;
        count
    }

    async fn fill<S: Store>(
        &self,
        store: &S,
        now: Time,
        deadline: Instant,
        count: &mut DayCount,
    ) -> Option<()> {
        let mut read = self.day.lock().await;
        let (grants, charges) = &mut *read;
        let none = BTreeMap::new();
        let founding = match &self.founding {
            Founding::Grants(g) => g.as_ref(),
            Founding::Unknown(why) => {
                if !grants.told_unknown {
                    tracing::warn!(
                        reason = %why,
                        "the number of founding issuance limits cannot be known"
                    );
                    grants.told_unknown = true;
                }
                &none
            }
        };
        let head = store.log_head().await.ok()?;
        grants.read(store, head, deadline).await?;
        let unread = grants.unread(founding, now);
        if !count.founding_unknown {
            count.unread = Some(unread.len() as u64);
        }
        grants.tell(unread);
        let limits = grants.readable(founding, now);
        let Some(start) = limits.iter().map(|l| now / l.length * l.length).min() else {
            *charges = Charges::default();
            count.day = Some(Box::new([]));
            return Some(());
        };
        charges.read(store, head, start, deadline).await?;
        count.day = Some(highest(&limits, charges, now));
        Some(())
    }

    /// Remember `asked` until it is logged or refused.
    pub fn ask(&self, asked: Asked, operation: &'static str, named: Named, now: Time) {
        let mut held = self.held();
        if held.waiting.len() >= MAX_TRACKED && !held.waiting.contains_key(&asked) {
            self.lost.store(true, Ordering::Relaxed);
            tracing::error!("too many issues and redemptions unanswered to remember one more");
            return;
        }
        held.waiting.entry(asked).or_insert(Waiting {
            operation,
            named,
            since: now,
        });
    }

    /// `asked` has its row, or its refusal is held: forget it.
    pub fn answered(&self, asked: &Asked) {
        self.held().waiting.remove(asked);
    }

    /// Hold `refusal` until [`Issuance::write`] writes it.
    pub fn refuse(&self, refusal: NewRefusal) {
        let mut held = self.held();
        if held.pending.iter().any(|p| p.door_key == refusal.door_key) {
            return;
        }
        if held.pending.len() >= MAX_PENDING {
            self.lost.store(true, Ordering::Relaxed);
            tracing::error!("too many refusals unwritten to hold one more");
            return;
        }
        held.pending.push(refusal);
    }

    /// Write every refusal held. `true` when none is left.
    pub async fn write<S: Store>(&self, store: &S) -> bool {
        let pending = self.held().pending.clone();
        for r in pending {
            match timeout(WRITE_WAIT, store.add_refusal(&r)).await {
                Ok(Ok(())) => self.held().pending.retain(|p| p.door_key != r.door_key),
                Ok(Err(e)) => {
                    tracing::error!(error = %e, "an issuance refusal is not written; it is held");
                    break;
                }
                Err(_) => {
                    tracing::error!("an issuance refusal is not written in time; it is held");
                    break;
                }
            }
        }
        self.held().pending.is_empty()
    }

    /// Keep as `ERR-DecisionUnavailable` every request remembered for [`UNANSWERED`] that the log
    /// still holds no row for. `false` when the store did not say for one of them.
    async fn give_up<S: Store>(&self, store: &S, now: Time, deadline: Instant) -> bool {
        let due: Vec<(Asked, Waiting)> = self
            .held()
            .waiting
            .iter()
            .filter(|(_, w)| now.saturating_sub(w.since) >= UNANSWERED)
            .map(|(a, w)| (a.clone(), w.clone()))
            .collect();
        for (asked, waiting) in due {
            if Instant::now() >= deadline {
                return false;
            }
            let Some(logged) = logged(store, &asked).await else {
                return false;
            };
            if !logged {
                self.refuse(door_refusal(
                    waiting.operation,
                    Some((&asked.principal, &asked.body_digest)),
                    waiting.named,
                    Refusal::DecisionUnavailable,
                    now,
                ));
            }
            self.answered(&asked);
        }
        true
    }

    /// What an instance does whether or not its signals are read, so that what it alone holds
    /// reaches the store: give up on the requests no one tried again, and write what is held.
    pub async fn keep<S: Store>(&self, store: &S, now: Time) {
        let _ = timeout_at(deadline(), self.give_up(store, now, deadline())).await;
        self.write(store).await;
    }

    /// The open refusals at `now`, after finding what is new.
    pub async fn refusals<S: Store>(&self, store: &S, now: Time) -> IssuanceRefusalsBody {
        self.refusals_by(store, now, deadline()).await
    }

    /// [`Issuance::refusals`], answered by `deadline`: not counted if not all of it was done by
    /// then, and what was done is kept.
    pub(crate) async fn refusals_by<S: Store>(
        &self,
        store: &S,
        now: Time,
        deadline: Instant,
    ) -> IssuanceRefusalsBody {
        let work = deadline.checked_sub(LIST_SHARE).unwrap_or(deadline);
        // Side by side: a slow write does not hold up the scan, nor a long scan the write.
        let keeping = async {
            let gave_up = timeout_at(work, self.give_up(store, now, work)).await;
            let written = timeout_at(work, self.write(store)).await;
            matches!((gave_up, written), (Ok(true), Ok(true)))
        };
        let scanning = async {
            let scanned = timeout_at(work, async {
                let _one = self.scanning.lock().await;
                scan(store, work).await
            })
            .await;
            matches!(scanned, Ok(Some(())))
        };
        let (kept, scanned) = tokio::join!(keeping, scanning);
        let listed = timeout_at(deadline, store.open_refusals(LISTED))
            .await
            .ok()
            .and_then(Result::ok);
        let counted = kept && scanned && listed.is_some() && !self.lost.load(Ordering::Relaxed);
        let listed = listed.unwrap_or_default();
        IssuanceRefusalsBody {
            counted,
            open: counted.then_some(listed.total),
            oldest: listed
                .oldest
                .into_iter()
                .map(|r| IssuanceRefusalBody {
                    refusal: r.refusal,
                    operation: r.operation,
                    asset: r.asset,
                    amount: r.amount,
                    code: r.code,
                })
                .collect(),
        }
    }
}

/// Whether the log holds the row of `asked`, under the principal's own domain or its party's.
async fn logged<S: Store>(store: &S, asked: &Asked) -> Option<bool> {
    let mut domains = vec![principal_domain(&asked.principal)];
    if let Some(party) = store.tie_of(&asked.principal).await.ok()? {
        domains.push(party_domain(&party));
    }
    for domain in domains {
        let row = store
            .find(&domain, Surface::Command, &asked.client_key)
            .await
            .ok()?;
        if row.is_some_and(|r| r.new.body_digest == asked.body_digest) {
            return Some(true);
        }
    }
    Some(false)
}

/// Every open refusal, oldest first (`aledgent-ingress issuance-refusals`).
pub async fn open<S: Store>(store: &S) -> Result<Vec<OpenRefusal>, String> {
    let all = store
        .open_refusals(u64::MAX)
        .await
        .map_err(|e| e.to_string())?;
    Ok(all.oldest)
}

/// `by` confirms refusal `id` (`aledgent-ingress confirm-issuance-refusal`): it stops paging, and
/// the entry keeps the name and the time. The name is recorded, not proven.
pub async fn confirm<S: Store>(store: &S, id: u64, by: &str, now: Time) -> Result<(), String> {
    let by = by.trim();
    if by.is_empty() {
        return Err("the name of who confirms it is empty".into());
    }
    match store.confirm_refusal(id, by, now).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!("no open issuance refusal has the number {id}")),
        Err(e) => Err(e.to_string()),
    }
}
