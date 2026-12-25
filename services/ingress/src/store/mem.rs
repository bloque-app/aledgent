// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The ingress store in memory: unit tests, and one replica whose log need not outlive it.
//! Clones share one store, so two replicas in one process share it as they would share
//! PostgreSQL. Leadership is a lease that its holder renews; a holder that stops renewing loses
//! it when the lease runs out.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use ledger_core::account::Time;
use ledger_core::lifecycle::keys::Surface;

use super::{
    Answering, Appended, Attempt, Carried, CommandRow, DoorError, HoldAppend, HoldKind,
    HoldRefusal, HoldRefusals, HoldRefused, HoldsDoor, HoldsLearnt, HoldsLogged, HoldsTurn,
    InputKind, NewRefusal, NewRow, OpenHold, OpenRefusal, OpenRefusals, OperatorRow,
    REFUSALS_PERIOD_MS, Recipient, Row, SUBMISSION, Status, Store, StoreError, SubmissionsLogged,
    is_issuance_grant_row, places,
};
use crate::boundary::InputKey;

#[derive(Default)]
struct Inner {
    rows: BTreeMap<u64, Row>,
    by_ref: HashMap<InputKey, u64>,
    by_key: HashMap<(String, Surface, String), u64>,
    /// Command rows by (principal, surface, client key): one per principal and key, whatever
    /// the domain (`REQ-OP-10`, finding `ingress-1`).
    by_principal_key: HashMap<(String, Surface, String), u64>,
    attempts: HashMap<String, Vec<Attempt>>,
    recipients: HashMap<String, Recipient>,
    answering: HashMap<String, Answering>,
    leader: Option<(String, Instant)>,
    next: u64,
    counters: HashMap<String, u32>,
    challenges: HashMap<[u8; 16], Time>,
    ties: HashMap<String, String>,
    feeds: HashMap<String, FeedLease>,
    verifiers: HashMap<String, crate::boundary::CredentialBody>,
    /// The fleet's roster (`T-038-21`): each instance's address and when its entry lapses.
    roster: HashMap<String, (String, Instant)>,
    /// Whether every read of a tie fails ([`MemStore::fail_tie_reads`]).
    tie_reads_fail: bool,
    /// Whether every write of a tie fails ([`MemStore::fail_tie_writes`]).
    tie_writes_fail: bool,
    /// The next append in this key domain waits for the gate ([`MemStore::stall_appends_in`]).
    stall_domain: Option<(String, Arc<tokio::sync::Notify>)>,
    /// The calls that fail ([`MemStore::fail`]).
    failing: std::collections::BTreeSet<String>,
    /// Every change of the door for new holds; the last one is how it stands (`REQ-CS-11`).
    door: Vec<HoldsDoor>,
    /// New holds refused, by why (`REQ-CS-12`).
    hold_refusals: BTreeMap<(u64, &'static str, bool), HoldRefusals>,
    /// The open holds, since when, and when the core last answered for each (`REQ-CS-12`).
    open_holds: HashMap<InputKey, OpenHold>,
    /// How far in the core's order the log was read for them.
    holds_read: Option<u64>,
    slow: (std::collections::BTreeSet<String>, Duration),
    /// The refusals kept, in the order they were (`T-018-16`).
    refusals: Vec<Kept>,
    refusal_scan: u64,
}

/// A refusal kept, and who confirmed it.
struct Kept {
    new: NewRefusal,
    confirmed: Option<(String, Time)>,
}

/// A partition's feed lease (`F-038`).
struct FeedLease {
    holder: String,
    epoch: u64,
    until: Instant,
    next_seq: u64,
}

/// The ingress store in memory.
#[derive(Clone)]
pub struct MemStore {
    inner: Arc<Mutex<Inner>>,
    lease: Duration,
    /// Whose turn it is to let a hold in (`REQ-CS-12`).
    turn: Arc<tokio::sync::Mutex<()>>,
}

impl MemStore {
    /// An empty store whose leader lease lasts `lease`.
    pub fn new(lease: Duration) -> MemStore {
        MemStore {
            inner: Arc::new(Mutex::new(Inner {
                next: 1,
                ..Inner::default()
            })),
            lease,
            turn: Arc::default(),
        }
    }

    /// Fail every read of a tie while `fail` holds, as a PostgreSQL store does for the first
    /// statements after a failover: for tests of the client key's domain (`REQ-OP-10`).
    pub fn fail_tie_reads(&self, fail: bool) {
        self.lock().tie_reads_fail = fail;
    }

    /// Fail every write of a tie while `fail` holds: for tests of the client key's domain
    /// (`REQ-OP-10`).
    pub fn fail_tie_writes(&self, fail: bool) {
        self.lock().tie_writes_fail = fail;
    }

    /// Hold the next command append in key domain `domain` until the returned gate is notified:
    /// for tests of a request in flight between its domain and its append (`REQ-OP-10`).
    pub fn stall_appends_in(&self, domain: &str) -> Arc<tokio::sync::Notify> {
        let gate = Arc::new(tokio::sync::Notify::new());
        self.lock().stall_domain = Some((domain.to_owned(), Arc::clone(&gate)));
        gate
    }

    /// Make these calls fail until the next call of this, as a store that does not answer: for
    /// tests of what ingress says when it cannot count (`T-018-16`). Each name is a method's.
    pub fn fail(&self, calls: &[&str]) {
        self.lock().failing = calls.iter().map(|c| (*c).to_owned()).collect();
    }

    /// Make the named calls of the store take `wait` before they answer, until called again.
    pub fn slow(&self, calls: &[&str], wait: Duration) {
        self.lock().slow = (calls.iter().map(|c| (*c).to_owned()).collect(), wait);
    }

    async fn answers(&self, call: &str) -> Result<(), StoreError> {
        let wait = {
            let g = self.lock();
            g.slow.0.contains(call).then_some(g.slow.1)
        };
        if let Some(wait) = wait {
            tokio::time::sleep(wait).await;
        }
        if self.lock().failing.contains(call) {
            return Err(StoreError("the store does not answer".into()));
        }
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }
}

fn row_mut(inner: &mut Inner, op_ref: InputKey) -> Result<&mut Row, StoreError> {
    let seq = *inner
        .by_ref
        .get(&op_ref)
        .ok_or_else(|| StoreError("no such row".into()))?;
    inner
        .rows
        .get_mut(&seq)
        .ok_or_else(|| StoreError("no such row".into()))
}

/// Give back the feed sequences from `from` on, under the lease `holder` holds at `epoch`.
fn unfeed_locked(
    inner: &mut Inner,
    partition: &str,
    holder: &str,
    epoch: u64,
    from: u64,
) -> Result<(), StoreError> {
    let now = Instant::now();
    match inner.feeds.get(partition) {
        Some(l) if l.holder == holder && l.epoch == epoch && l.until > now => {}
        _ => return Err(StoreError::fenced()),
    }
    let tail = inner
        .rows
        .values()
        .filter(|r| r.feed_seq.is_some_and(|s| s >= from));
    if tail.clone().any(|r| r.status == Status::Decided) {
        return Err(StoreError(
            "a decided row holds a sequence to give back".into(),
        ));
    }
    let keys: Vec<u64> = tail.map(|r| r.seq).collect();
    for k in keys {
        if let Some(r) = inner.rows.get_mut(&k) {
            r.feed_seq = None;
        }
    }
    if let Some(l) = inner.feeds.get_mut(partition) {
        l.next_seq = l.next_seq.min(from);
    }
    Ok(())
}

/// The highest number the core gave to a row of the log.
fn add_open(inner: &mut Inner, op_ref: InputKey, since: Time, now: Time) {
    inner.open_holds.entry(op_ref).or_insert(OpenHold {
        op_ref,
        since,
        answered_at: now,
        unsubmitted: false,
    });
}

fn last_decided(inner: &Inner) -> u64 {
    let seqs = inner.rows.values().filter_map(|r| r.core_input_seq);
    seqs.max().unwrap_or(0)
}

/// One append, under the store's lock. A row the reference or the key holds already is answered
/// with it; otherwise `refused` appends nothing (`REQ-CS-11`).
fn append_row(
    inner: &mut Inner,
    row: NewRow,
    refused: Option<HoldAppend>,
) -> Result<HoldAppend, StoreError> {
    let keys = match (&row.kind, &row.caller, &row.client_key, &row.key_domain) {
        (InputKind::Command, Some(c), Some(k), Some(d)) => Some((
            (d.clone(), row.surface, k.clone()),
            (c.principal.clone(), row.surface, k.clone()),
        )),
        (InputKind::Command, _, _, _) => {
            return Err(StoreError(
                "a command needs a principal, a client key and its domain".into(),
            ));
        }
        _ => None,
    };
    // This append's own row, logged by an earlier try: still the new row it made.
    if let Some(seq) = inner.by_ref.get(&row.op_ref) {
        return Ok(HoldAppend::Appended(Appended::New(inner.rows[seq].clone())));
    }
    // The principal's own row first: a repeat of its own request is answered from it.
    if let Some((domain, principal)) = &keys
        && let Some(seq) = inner
            .by_principal_key
            .get(principal)
            .or_else(|| inner.by_key.get(domain))
    {
        let existing = inner.rows[seq].clone();
        return Ok(HoldAppend::Appended(Appended::Existing(existing)));
    }
    if let Some(refused) = refused {
        return Ok(refused);
    }
    let seq = inner.next;
    inner.next += 1;
    let stored = Row {
        seq,
        new: row,
        status: Status::Received,
        forwarded_at: None,
        core_input_seq: None,
        core_reply: None,
        decided_at: None,
        replied_at: None,
        completed_at: None,
        submitted_at: None,
        feed_seq: None,
    };
    inner.by_ref.insert(stored.new.op_ref, seq);
    if let Some((domain, principal)) = keys {
        inner.by_key.insert(domain, seq);
        inner.by_principal_key.insert(principal, seq);
    }
    inner.rows.insert(seq, stored.clone());
    Ok(HoldAppend::Appended(Appended::New(stored)))
}

impl MemStore {
    /// What every append does before it takes the store's lock: fail or wait, if a test asked.
    async fn arrive(&self, row: &NewRow) -> Result<(), StoreError> {
        self.answers("append").await?;
        let gate = {
            let mut inner = self.lock();
            match &inner.stall_domain {
                Some((d, _)) if row.key_domain.as_deref() == Some(d.as_str()) => {
                    inner.stall_domain.take().map(|(_, g)| g)
                }
                _ => None,
            }
        };
        if let Some(g) = gate {
            g.notified().await;
        }
        Ok(())
    }
}

impl Store for MemStore {
    async fn sign_count(&self, credential: &str) -> Result<Option<u32>, StoreError> {
        Ok(self.lock().counters.get(credential).copied())
    }

    async fn raise_sign_count(&self, credential: &str, count: u32) -> Result<bool, StoreError> {
        let mut inner = self.lock();
        let c = inner.counters.entry(credential.to_owned()).or_insert(0);
        if *c >= count {
            return Ok(false);
        }
        *c = count;
        Ok(true)
    }

    async fn use_challenge(
        &self,
        nonce: [u8; 16],
        expires_at: Time,
        now: Time,
    ) -> Result<bool, StoreError> {
        let mut inner = self.lock();
        let cutoff = now.saturating_sub(super::SPENT_MARGIN_MS);
        inner.challenges.retain(|_, exp| *exp > cutoff);
        // As PostgreSQL's `ON CONFLICT DO NOTHING`: a refused second use keeps the first expiry.
        match inner.challenges.entry(nonce) {
            std::collections::hash_map::Entry::Occupied(_) => Ok(false),
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert(expires_at);
                Ok(true)
            }
        }
    }

    async fn find(
        &self,
        domain: &str,
        surface: Surface,
        client_key: &str,
    ) -> Result<Option<Row>, StoreError> {
        self.answers("find").await?;
        let inner = self.lock();
        Ok(inner
            .by_key
            .get(&(domain.to_owned(), surface, client_key.to_owned()))
            .and_then(|seq| inner.rows.get(seq))
            .cloned())
    }

    async fn tie_of(&self, principal: &str) -> Result<Option<String>, StoreError> {
        let inner = self.lock();
        if inner.tie_reads_fail {
            return Err(StoreError("a tie read failed (injected)".into()));
        }
        Ok(inner.ties.get(principal).cloned())
    }

    async fn put_tie(&self, principal: &str, party: &str) -> Result<(), StoreError> {
        let mut inner = self.lock();
        if inner.tie_writes_fail {
            return Err(StoreError("a tie write failed (injected)".into()));
        }
        inner
            .ties
            .entry(principal.to_owned())
            .or_insert_with(|| party.to_owned());
        Ok(())
    }

    async fn restore_pass_through(&self, entries: &[Carried]) -> Result<u64, StoreError> {
        let mut inner = self.lock();
        let mut written = 0;
        for e in entries {
            let seq = *inner.by_ref.get(&e.op_ref).ok_or_else(|| {
                StoreError("the received-log has no row for an exported operation".into())
            })?;
            let row = inner
                .rows
                .get_mut(&seq)
                .ok_or_else(|| StoreError("a row index without its row".into()))?;
            let sender = row.new.caller.as_ref().map(|c| c.principal.as_str());
            if row.new.kind != InputKind::Command || sender != Some(e.principal.as_str()) {
                return Err(StoreError(
                    "an exported operation's row was sent by another principal".into(),
                ));
            }
            match &row.new.pass_through {
                Some(p) if *p == e.pass_through => {}
                Some(_) => {
                    return Err(StoreError(
                        "a row holds other pass-through data than the export".into(),
                    ));
                }
                None => {
                    row.new.pass_through = Some(e.pass_through.clone());
                    written += 1;
                }
            }
        }
        Ok(written)
    }

    async fn append(&self, row: NewRow) -> Result<Appended, StoreError> {
        self.answers("append").await?;
        let gate = {
            let mut inner = self.lock();
            match &inner.stall_domain {
                Some((d, _)) if row.key_domain.as_deref() == Some(d.as_str()) => {
                    inner.stall_domain.take().map(|(_, g)| g)
                }
                _ => None,
            }
        };
        if let Some(g) = gate {
            g.notified().await;
        }
        let mut inner = self.lock();
        match append_row(&mut inner, row, None)? {
            HoldAppend::Appended(a) => Ok(a),
            HoldAppend::Closed | HoldAppend::Full => {
                Err(StoreError("an append was refused as a hold".into()))
            }
        }
    }

    async fn append_hold(
        &self,
        row: NewRow,
        kind: HoldKind,
        ceiling: Option<u32>,
    ) -> Result<HoldAppend, StoreError> {
        self.arrive(&row).await?;
        let mut inner = self.lock();
        // Both read under the lock that appends, so nothing can come between.
        let refused = if inner.door.last().is_some_and(|d| d.closed.refuses(kind)) {
            Some(HoldAppend::Closed)
        } else {
            let open: Vec<_> = inner.open_holds.values().copied().collect();
            let open = places(&open, row.received_at);
            ceiling
                .is_some_and(|c| open >= u64::from(c))
                .then_some(HoldAppend::Full)
        };
        let appended = append_row(&mut inner, row, refused)?;
        if let (Some(_), HoldAppend::Appended(Appended::New(row))) = (ceiling, &appended) {
            let at = row.new.received_at;
            add_open(&mut inner, row.new.op_ref, at, at);
        }
        Ok(appended)
    }

    async fn holds_logged(&self) -> Result<HoldsLogged, StoreError> {
        self.answers("holds_logged").await?;
        let inner = self.lock();
        let undecided = |r: &&Row| r.new.reserves && r.status != Status::Decided;
        Ok(HoldsLogged {
            through: last_decided(&inner),
            undecided: inner
                .rows
                .values()
                .filter(undecided)
                .map(|r| (r.new.op_ref, r.new.received_at))
                .collect(),
        })
    }

    async fn read_open_holds(&self, now: Time) -> Result<bool, StoreError> {
        self.answers("read_open_holds").await?;
        let mut inner = self.lock();
        let Some(from) = inner.holds_read else {
            return Ok(false);
        };
        let new = |r: &&Row| r.new.reserves && r.core_input_seq.is_none_or(|n| n > from);
        let found: Vec<_> = inner
            .rows
            .values()
            .filter(new)
            .map(|r| (r.new.op_ref, r.new.received_at))
            .collect();
        for (op, since) in found {
            add_open(&mut inner, op, since, now);
        }
        inner.holds_read = Some(from.max(last_decided(&inner)));
        Ok(true)
    }

    async fn forget_open_holds_read(&self) -> Result<(), StoreError> {
        self.answers("forget_open_holds_read").await?;
        let mut inner = self.lock();
        inner.holds_read = None;
        for h in inner.open_holds.values_mut() {
            h.unsubmitted = false;
        }
        Ok(())
    }

    async fn open_holds(&self) -> Result<Vec<OpenHold>, StoreError> {
        self.answers("open_holds").await?;
        let inner = self.lock();
        let mut open: Vec<_> = inner.open_holds.values().copied().collect();
        open.sort_by_key(|h| (h.since, h.op_ref.0));
        Ok(open)
    }

    async fn submissions_logged(&self, op_ref: InputKey) -> Result<SubmissionsLogged, StoreError> {
        self.answers("submissions_logged").await?;
        let inner = self.lock();
        let of = |op: &InputKey| inner.rows.values().find(|r| r.new.op_ref == *op);
        let Some(from) = of(&op_ref).and_then(|r| r.core_input_seq) else {
            return Ok(SubmissionsLogged::default());
        };
        let through = last_decided(&inner);
        let seqs = inner.rows.values().filter_map(|r| r.core_input_seq);
        let last = inner
            .rows
            .values()
            .find(|r| r.core_input_seq == Some(through));
        Ok(SubmissionsLogged {
            complete: seqs.filter(|n| *n >= from).count() as u64 == through - from + 1,
            last: last.map_or(0, |r| r.new.received_at),
            maybe: inner
                .rows
                .values()
                .filter(|r| r.new.kind == InputKind::Command)
                .filter(|r| r.core_input_seq.is_none_or(|n| n > from))
                .filter(|r| {
                    r.new
                        .body
                        .windows(SUBMISSION.len())
                        .any(|w| w == SUBMISSION.as_bytes())
                })
                .map(|r| (r.new.body.clone(), r.core_reply.clone()))
                .collect(),
        })
    }

    async fn update_open_holds(&self, learnt: HoldsLearnt, now: Time) -> Result<(), StoreError> {
        self.answers("update_open_holds").await?;
        let mut inner = self.lock();
        for (op, since) in learnt.open {
            add_open(&mut inner, op, since, now);
        }
        for (op, in_review) in learnt.answered {
            if let Some(h) = inner.open_holds.get_mut(&op) {
                h.answered_at = now.max(h.answered_at);
                h.unsubmitted &= in_review;
            }
        }
        for op in learnt.unsubmitted {
            if let Some(h) = inner.open_holds.get_mut(&op) {
                h.unsubmitted = true;
            }
        }
        for op in learnt.ended {
            inner.open_holds.remove(&op);
        }
        inner.holds_read = inner.holds_read.max(learnt.through);
        Ok(())
    }

    async fn holds_turn(&self, wait: Duration) -> Result<HoldsTurn, StoreError> {
        self.answers("holds_turn").await?;
        let turn = Arc::clone(&self.turn).lock_owned();
        let turn = tokio::time::timeout(wait, turn).await;
        Ok(HoldsTurn::new(
            turn.map_err(|_| StoreError("no turn".into()))?,
        ))
    }

    async fn count_hold_refused(&self, refusal: HoldRefusal, now: Time) -> Result<(), StoreError> {
        let mut inner = self.lock();
        let hour = now / REFUSALS_PERIOD_MS;
        let key = (hour, refusal.why.as_str(), refusal.in_review);
        let r = inner.hold_refusals.entry(key).or_default();
        r.refused += 1;
        r.last_at = r.last_at.max(Some(now));
        Ok(())
    }

    async fn holds_refused(&self, why: HoldRefused) -> Result<HoldRefusals, StoreError> {
        self.answers("holds_refused").await?;
        let inner = self.lock();
        let of = |(k, _): &(&(u64, &str, bool), &HoldRefusals)| k.1 == why.as_str();
        Ok(inner
            .hold_refusals
            .iter()
            .filter(of)
            .fold(HoldRefusals::default(), |a, (_, r)| HoldRefusals {
                refused: a.refused + r.refused,
                last_at: a.last_at.max(r.last_at),
            }))
    }

    async fn new_holds(&self) -> Result<HoldsDoor, StoreError> {
        self.answers("new_holds").await?;
        Ok(self.lock().door.last().cloned().unwrap_or_default())
    }

    async fn set_new_holds(&self, door: HoldsDoor, _wait: Duration) -> Result<(), DoorError> {
        self.answers("set_new_holds")
            .await
            .map_err(DoorError::Unchanged)?;
        // The two ways a commit fails: the change not saved, and saved.
        self.answers("set_new_holds.commit")
            .await
            .map_err(DoorError::Unknown)?;
        // Appends check and insert under one lock: none is half done here.
        self.lock().door.push(door);
        self.answers("set_new_holds.committed")
            .await
            .map_err(DoorError::Unknown)?;
        Ok(())
    }

    async fn new_holds_changes(&self) -> Result<Vec<HoldsDoor>, StoreError> {
        Ok(self.lock().door.clone())
    }

    async fn undecided_holds(&self) -> Result<u64, StoreError> {
        self.answers("undecided_holds").await?;
        Ok(self
            .lock()
            .rows
            .values()
            .filter(|r| r.new.reserves && r.status != Status::Decided)
            .count() as u64)
    }

    async fn get(&self, op_ref: InputKey) -> Result<Option<Row>, StoreError> {
        self.answers("get").await?;
        let inner = self.lock();
        Ok(inner
            .by_ref
            .get(&op_ref)
            .and_then(|s| inner.rows.get(s))
            .cloned())
    }

    async fn next_undecided(&self) -> Result<Option<Row>, StoreError> {
        Ok(self.next_undecided_batch(1).await?.into_iter().next())
    }

    async fn next_undecided_batch(&self, n: usize) -> Result<Vec<Row>, StoreError> {
        let inner = self.lock();
        let undecided = || inner.rows.values().filter(|r| r.status != Status::Decided);
        // F-038: rows in flight first, by the feed sequence they were given.
        let mut in_flight: Vec<&Row> = undecided().filter(|r| r.feed_seq.is_some()).collect();
        in_flight.sort_by_key(|r| r.feed_seq);
        let fresh = || undecided().filter(|r| r.feed_seq.is_none());
        Ok(in_flight
            .into_iter()
            .chain(fresh().filter(|r| r.new.overtakes))
            .chain(fresh().filter(|r| !r.new.overtakes && r.new.reserves))
            .chain(fresh().filter(|r| !r.new.overtakes && !r.new.reserves))
            .take(n)
            .cloned()
            .collect())
    }

    async fn mark_forwarded(&self, op_ref: InputKey, at: Time) -> Result<Row, StoreError> {
        let mut inner = self.lock();
        let row = row_mut(&mut inner, op_ref)?;
        if row.status == Status::Received {
            row.status = Status::Forwarded;
            row.forwarded_at = Some(at);
        }
        Ok(row.clone())
    }

    async fn mark_decided(
        &self,
        op_ref: InputKey,
        core_input_seq: u64,
        reply: Vec<u8>,
        at: Time,
    ) -> Result<(), StoreError> {
        let mut inner = self.lock();
        let taken = inner
            .rows
            .values()
            .any(|r| r.core_input_seq == Some(core_input_seq) && r.new.op_ref != op_ref);
        if taken {
            return Err(StoreError(format!(
                "core input {core_input_seq} is already recorded on another row"
            )));
        }
        let row = row_mut(&mut inner, op_ref)?;
        if row.status != Status::Decided {
            row.status = Status::Decided;
            row.core_input_seq = Some(core_input_seq);
            row.core_reply = Some(reply);
            row.decided_at = Some(at);
        }
        Ok(())
    }

    async fn mark_replied_many(
        &self,
        stamps: &[(InputKey, Time)],
    ) -> Result<Vec<(InputKey, Time)>, StoreError> {
        let mut inner = self.lock();
        for (op_ref, at) in stamps {
            // A row that is not here is not an error: the stamp is best-effort (`T-009-25`).
            if let Ok(row) = row_mut(&mut inner, *op_ref) {
                row.replied_at.get_or_insert(*at);
            }
        }
        // One lock over the whole store: no row is ever held by another writer.
        Ok(Vec::new())
    }

    async fn mark_completed(
        &self,
        op_ref: InputKey,
        at: Time,
        principal: Option<&str>,
    ) -> Result<Option<Time>, StoreError> {
        let mut inner = self.lock();
        let Ok(row) = row_mut(&mut inner, op_ref) else {
            return Ok(None);
        };
        let sender = row.new.caller.as_ref().map(|c| c.principal.as_str());
        if row.new.kind != InputKind::Command
            || row.completed_at.is_some()
            || principal.is_some_and(|p| sender != Some(p))
        {
            return Ok(None);
        }
        row.completed_at = Some(at);
        Ok(Some(row.submitted_at.unwrap_or(row.new.received_at)))
    }

    async fn mark_submitted(&self, op_ref: InputKey, at: Time) -> Result<bool, StoreError> {
        let mut inner = self.lock();
        let Ok(row) = row_mut(&mut inner, op_ref) else {
            return Ok(false);
        };
        let withdrawal = row.new.kind == InputKind::Command
            && serde_json::from_slice::<serde_json::Value>(&row.new.body)
                .is_ok_and(|b| b["command"] == "withdraw");
        if !withdrawal || row.submitted_at.is_some() {
            return Ok(false);
        }
        row.submitted_at = Some(at);
        Ok(true)
    }

    async fn oldest_undecided(&self) -> Result<Option<Time>, StoreError> {
        self.answers("oldest_undecided").await?;
        Ok(self
            .lock()
            .rows
            .values()
            .filter(|r| r.status != Status::Decided)
            .map(|r| r.new.received_at)
            .min())
    }

    async fn log_head(&self) -> Result<u64, StoreError> {
        self.answers("log_head").await?;
        Ok(self.lock().rows.values().map(|r| r.seq).max().unwrap_or(0))
    }

    async fn operator_rows(&self, after: u64, to: u64) -> Result<Vec<OperatorRow>, StoreError> {
        self.answers("operator_rows").await?;
        let mut rows: Vec<_> = self
            .lock()
            .rows
            .values()
            .filter(|r| r.new.kind == InputKind::Command && r.new.surface == Surface::Operator)
            .filter(|r| r.seq > after && r.seq <= to)
            .map(|r| OperatorRow {
                seq: r.seq,
                body: r.new.body.clone(),
                decided: r.core_reply.clone().zip(r.decided_at),
            })
            .collect();
        rows.sort_by_key(|r| r.seq);
        Ok(rows)
    }

    async fn issuance_grant_rows(
        &self,
        after: u64,
        to: u64,
    ) -> Result<Vec<OperatorRow>, StoreError> {
        self.answers("issuance_grant_rows").await?;
        let mut rows: Vec<_> = self
            .lock()
            .rows
            .values()
            .filter(|r| r.seq > after && r.seq <= to)
            .filter(|r| r.new.kind == InputKind::Command)
            .filter(|r| is_issuance_grant_row(r.new.surface, &r.new.body))
            .map(|r| OperatorRow {
                seq: r.seq,
                body: r.new.body.clone(),
                decided: r.core_reply.clone().zip(r.decided_at),
            })
            .collect();
        rows.sort_by_key(|r| r.seq);
        Ok(rows)
    }

    async fn command_rows(&self, after: u64, to: u64) -> Result<Vec<CommandRow>, StoreError> {
        self.answers("command_rows").await?;
        let mut rows: Vec<_> = self
            .lock()
            .rows
            .values()
            .filter(|r| r.new.kind == InputKind::Command && r.new.surface == Surface::Command)
            .filter(|r| r.seq > after && r.seq <= to)
            .map(|r| CommandRow {
                seq: r.seq,
                op_ref: r.new.op_ref,
                principal: r
                    .new
                    .caller
                    .as_ref()
                    .map_or_else(String::new, |c| c.principal.clone()),
                body: r.new.body.clone(),
                received_at: r.new.received_at,
                forwarded_at: r.forwarded_at,
                decided: r.core_reply.clone().zip(r.decided_at),
            })
            .collect();
        rows.sort_by_key(|r| r.seq);
        Ok(rows)
    }

    async fn add_refusal(&self, refusal: &NewRefusal) -> Result<(), StoreError> {
        self.answers("add_refusal").await?;
        let mut inner = self.lock();
        let kept = inner.refusals.iter().any(|k| {
            (refusal.op_ref.is_some() && k.new.op_ref == refusal.op_ref)
                || (refusal.door_key.is_some()
                    && k.new.door_key == refusal.door_key
                    && k.confirmed.is_none())
        });
        if !kept {
            inner.refusals.push(Kept {
                new: refusal.clone(),
                confirmed: None,
            });
        }
        Ok(())
    }

    async fn open_refusals(&self, limit: u64) -> Result<OpenRefusals, StoreError> {
        self.answers("open_refusals").await?;
        let inner = self.lock();
        let open = || {
            inner
                .refusals
                .iter()
                .enumerate()
                .filter(|(_, k)| k.confirmed.is_none())
        };
        Ok(OpenRefusals {
            total: open().count() as u64,
            oldest: open()
                .take(usize::try_from(limit).unwrap_or(usize::MAX))
                .map(|(i, k)| OpenRefusal {
                    refusal: i as u64 + 1,
                    operation: k.new.operation.clone(),
                    asset: k.new.asset.clone(),
                    amount: k.new.amount.clone(),
                    code: k.new.code.clone(),
                    refused_at: k.new.refused_at,
                })
                .collect(),
        })
    }

    async fn confirm_refusal(&self, id: u64, by: &str, at: Time) -> Result<bool, StoreError> {
        self.answers("confirm_refusal").await?;
        let mut inner = self.lock();
        let kept = id
            .checked_sub(1)
            .and_then(|i| usize::try_from(i).ok())
            .and_then(|i| inner.refusals.get_mut(i));
        match kept {
            Some(k) if k.confirmed.is_none() => {
                k.confirmed = Some((by.to_owned(), at));
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    async fn refusal_scan(&self) -> Result<u64, StoreError> {
        self.answers("refusal_scan").await?;
        Ok(self.lock().refusal_scan)
    }

    async fn set_refusal_scan(&self, position: u64, head: u64) -> Result<(), StoreError> {
        self.answers("set_refusal_scan").await?;
        let mut inner = self.lock();
        inner.refusal_scan = inner.refusal_scan.min(head).max(position);
        Ok(())
    }

    async fn rows(&self) -> Result<Vec<Row>, StoreError> {
        Ok(self.lock().rows.values().cloned().collect())
    }

    async fn delivery_pending(&self, notification: &str) -> Result<bool, StoreError> {
        let inner = self.lock();
        Ok(inner.rows.values().any(|r| {
            r.new.kind == InputKind::Delivery
                && r.status != Status::Decided
                && r.new.client_key.as_deref() == Some(notification)
        }))
    }

    async fn tick_pending(&self) -> Result<bool, StoreError> {
        Ok(self
            .lock()
            .rows
            .values()
            .any(|r| r.new.kind == InputKind::Tick && r.status != Status::Decided))
    }

    async fn record_attempt(&self, a: Attempt) -> Result<(), StoreError> {
        self.lock()
            .attempts
            .entry(a.notification.clone())
            .or_default()
            .push(a);
        Ok(())
    }

    async fn last_attempt(&self, notification: &str) -> Result<Option<Attempt>, StoreError> {
        Ok(self
            .lock()
            .attempts
            .get(notification)
            .and_then(|v| v.last())
            .cloned())
    }

    async fn attempts(&self, notification: &str) -> Result<u64, StoreError> {
        Ok(self
            .lock()
            .attempts
            .get(notification)
            .map_or(0, |v| v.len() as u64))
    }

    async fn recipient(&self, principal: &str) -> Result<Option<Recipient>, StoreError> {
        Ok(self.lock().recipients.get(principal).cloned())
    }

    async fn put_recipient(&self, r: Recipient) -> Result<(), StoreError> {
        self.lock().recipients.insert(r.principal.clone(), r);
        Ok(())
    }

    async fn answering(&self, principal: &str) -> Result<Option<Answering>, StoreError> {
        Ok(self.lock().answering.get(principal).cloned())
    }

    async fn put_answering(&self, a: Answering) -> Result<(), StoreError> {
        self.lock().answering.insert(a.principal.clone(), a);
        Ok(())
    }

    async fn try_lead(&self, replica: &str) -> Result<bool, StoreError> {
        let mut inner = self.lock();
        let now = Instant::now();
        let free = match &inner.leader {
            None => true,
            Some((holder, until)) => holder == replica || *until <= now,
        };
        if free {
            inner.leader = Some((replica.to_owned(), now + self.lease));
        }
        Ok(free)
    }

    async fn resign(&self, replica: &str) -> Result<(), StoreError> {
        let mut inner = self.lock();
        if inner.leader.as_ref().is_some_and(|(h, _)| h == replica) {
            inner.leader = None;
        }
        Ok(())
    }

    async fn try_feed(
        &self,
        partition: &str,
        holder: &str,
        lease: Duration,
    ) -> Result<Option<u64>, StoreError> {
        let mut inner = self.lock();
        let now = Instant::now();
        match inner.feeds.get_mut(partition) {
            None => {
                inner.feeds.insert(
                    partition.to_owned(),
                    FeedLease {
                        holder: holder.to_owned(),
                        epoch: 1,
                        until: now + lease,
                        next_seq: 1,
                    },
                );
                Ok(Some(1))
            }
            Some(l) if l.holder == holder && l.until > now => {
                l.until = now + lease;
                Ok(Some(l.epoch))
            }
            Some(l) if l.until <= now => {
                l.holder = holder.to_owned();
                l.epoch += 1;
                l.until = now + lease;
                Ok(Some(l.epoch))
            }
            Some(_) => Ok(None),
        }
    }

    async fn release_feed(&self, partition: &str, holder: &str) -> Result<(), StoreError> {
        let mut inner = self.lock();
        if let Some(l) = inner.feeds.get_mut(partition)
            && l.holder == holder
        {
            l.until = Instant::now();
        }
        Ok(())
    }

    async fn feed_live(&self, partition: &str) -> Result<bool, StoreError> {
        let now = Instant::now();
        Ok(self
            .lock()
            .feeds
            .get(partition)
            .is_some_and(|l| l.until > now))
    }

    async fn mark_fed(
        &self,
        partition: &str,
        holder: &str,
        epoch: u64,
        op_refs: &[InputKey],
        at: Time,
    ) -> Result<Vec<Row>, StoreError> {
        self.answers("mark_fed").await?;
        let mut inner = self.lock();
        let now = Instant::now();
        let mut next = match inner.feeds.get(partition) {
            Some(l) if l.holder == holder && l.epoch == epoch && l.until > now => l.next_seq,
            _ => return Err(StoreError::fenced()),
        };
        let mut out = Vec::with_capacity(op_refs.len());
        for r in op_refs {
            let row = row_mut(&mut inner, *r)?;
            if row.status == Status::Received {
                row.status = Status::Forwarded;
                row.forwarded_at = Some(at);
            }
            if row.feed_seq.is_none() && row.status != Status::Decided {
                row.feed_seq = Some(next);
                next += 1;
            }
            out.push(row.clone());
        }
        if let Some(l) = inner.feeds.get_mut(partition) {
            l.next_seq = next;
        }
        Ok(out)
    }

    async fn unfeed(
        &self,
        partition: &str,
        holder: &str,
        epoch: u64,
        from: u64,
    ) -> Result<(), StoreError> {
        unfeed_locked(&mut self.lock(), partition, holder, epoch, from)
    }

    async fn unfeed_in_flight(
        &self,
        partition: &str,
        holder: &str,
        epoch: u64,
        from: u64,
    ) -> Result<u64, StoreError> {
        // One lock, so the sequences and the epoch move together.
        let mut inner = self.lock();
        unfeed_locked(&mut inner, partition, holder, epoch, from)?;
        let lease = inner
            .feeds
            .get_mut(partition)
            .ok_or_else(StoreError::fenced)?;
        lease.epoch += 1;
        Ok(lease.epoch)
    }

    async fn copy_verifier(
        &self,
        credential: &str,
        found: Option<&crate::boundary::CredentialBody>,
        _at: Time,
    ) -> Result<(), StoreError> {
        let mut inner = self.lock();
        match found {
            Some(f) => {
                inner.verifiers.insert(credential.to_owned(), f.clone());
            }
            None => {
                inner.verifiers.remove(credential);
            }
        }
        Ok(())
    }

    async fn copied_verifier(
        &self,
        credential: &str,
    ) -> Result<Option<crate::boundary::CredentialBody>, StoreError> {
        Ok(self.lock().verifiers.get(credential).cloned())
    }

    async fn advertise(
        &self,
        instance: &str,
        address: &str,
        ttl: Duration,
    ) -> Result<Vec<crate::stream::RosterEntry>, StoreError> {
        let mut inner = self.lock();
        let now = Instant::now();
        inner
            .roster
            .insert(instance.to_owned(), (address.to_owned(), now + ttl));
        inner.roster.retain(|_, (_, until)| *until > now);
        let mut live: Vec<crate::stream::RosterEntry> = inner
            .roster
            .iter()
            .map(|(i, (a, _))| crate::stream::RosterEntry {
                instance: i.clone(),
                address: a.clone(),
            })
            .collect();
        live.sort();
        Ok(live)
    }

    async fn withdraw(&self, instance: &str) -> Result<(), StoreError> {
        self.lock().roster.remove(instance);
        Ok(())
    }
}

#[cfg(test)]
mod passkey_tests {
    use super::*;

    #[test]
    fn f_028_a_sign_count_only_rises_and_a_challenge_is_used_once() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let s = MemStore::new(Duration::from_secs(1));
            assert_eq!(s.sign_count("c").await.unwrap(), None);
            assert!(s.raise_sign_count("c", 5).await.unwrap());
            assert!(!s.raise_sign_count("c", 5).await.unwrap());
            assert!(!s.raise_sign_count("c", 4).await.unwrap());
            assert_eq!(s.sign_count("c").await.unwrap(), Some(5));
            assert!(s.use_challenge([1; 16], 100, 10).await.unwrap());
            assert!(!s.use_challenge([1; 16], 100, 20).await.unwrap());
            // Kept past its expiry for the margin (amendment 0037, `T-040-03`), pruned after it;
            // an expired challenge never checks anyway.
            assert!(
                !s.use_challenge([1; 16], 300, 99 + crate::store::SPENT_MARGIN_MS)
                    .await
                    .unwrap()
            );
            assert!(
                s.use_challenge([1; 16], 300, 100 + crate::store::SPENT_MARGIN_MS)
                    .await
                    .unwrap()
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(n: u8, reserves: bool) -> NewRow {
        NewRow {
            op_ref: InputKey([n; 16]),
            kind: crate::store::InputKind::Tick,
            caller: None,
            surface: Surface::Command,
            client_key: None,
            key_domain: None,
            key_derived: false,
            body_digest: [n; 32],
            body: Vec::new(),
            pass_through: None,
            reserves,
            overtakes: false,
            synchronous: false,
            received_at: u64::from(n),
            arrived_at: None,
        }
    }

    /// A command of `principal` under client key `k2` in key domain `domain`.
    fn command(n: u8, principal: &str, domain: &str) -> NewRow {
        NewRow {
            kind: crate::store::InputKind::Command,
            caller: Some(crate::store::RowCaller {
                principal: principal.into(),
                credential: "c".into(),
                on_behalf_of: None,
            }),
            client_key: Some("k2".into()),
            key_domain: Some(domain.into()),
            ..row(n, false)
        }
    }

    /// Finding `ingress-1` (`REQ-OP-10`): when an append conflicts on both command indexes, the
    /// row it takes is the principal's own, not the other principal's that holds the domain's
    /// key; an append whose reference is logged already (an earlier try) is its own new row.
    #[tokio::test]
    async fn req_op_10_the_principals_own_row_is_taken_first() {
        let s = MemStore::new(Duration::from_secs(1));
        let taken = |a: Appended| match a {
            Appended::Existing(r) => r.new.op_ref,
            Appended::New(r) => panic!("a second row: {:?}", r.new.op_ref),
        };
        assert!(matches!(
            s.append(command(10, "bob", "party:x")).await.unwrap(),
            Appended::New(_)
        ));
        assert!(matches!(
            s.append(command(11, "alice", "alice")).await.unwrap(),
            Appended::New(_)
        ));
        assert_eq!(
            taken(s.append(command(12, "alice", "party:x")).await.unwrap()),
            InputKey([11; 16]),
            "alice's own row"
        );
        match s.append(command(11, "alice", "alice")).await.unwrap() {
            Appended::New(r) => assert_eq!(r.new.op_ref, InputKey([11; 16])),
            other => panic!("an earlier try's row is this append's: {other:?}"),
        }
        assert_eq!(s.rows().await.unwrap().len(), 2);
    }

    /// `T-031-04`: a batch of undecided rows comes in the order successive single reads give:
    /// reservations first, then arrival order; decided rows are left out.
    #[tokio::test]
    async fn t_031_04_a_batch_of_rows_is_in_forwarding_order() {
        let s = MemStore::new(std::time::Duration::from_secs(1));
        for (n, reserves) in [(1, false), (2, true), (3, false), (4, true), (5, false)] {
            s.append(row(n, reserves)).await.unwrap();
        }
        s.mark_decided(InputKey([3; 16]), 1, Vec::new(), 9)
            .await
            .unwrap();
        let refs = |rows: Vec<Row>| rows.iter().map(|r| r.new.op_ref.0[0]).collect::<Vec<_>>();
        assert_eq!(
            refs(s.next_undecided_batch(10).await.unwrap()),
            vec![2, 4, 1, 5]
        );
        assert_eq!(
            refs(s.next_undecided_batch(3).await.unwrap()),
            vec![2, 4, 1]
        );
        assert_eq!(
            s.next_undecided().await.unwrap().map(|r| r.new.op_ref.0[0]),
            Some(2)
        );
    }

    /// `T-037-04` (`REQ-RT-20`, amendment 0035): a row that overtakes goes before reservations and
    /// every other row not yet sent, however late it was logged; a row already given a feed
    /// sequence (it may have run) still goes before it; decided rows are left out.
    #[tokio::test]
    async fn t_037_04_a_row_that_overtakes_goes_before_the_queue_but_not_before_rows_in_flight() {
        use crate::feed::BOOK;
        let s = MemStore::new(Duration::from_secs(1));
        let long = Duration::from_secs(60);
        assert_eq!(s.try_feed(BOOK, "a", long).await.unwrap(), Some(1));
        let refs = |rows: Vec<Row>| rows.iter().map(|r| r.new.op_ref.0[0]).collect::<Vec<_>>();
        let k = |n: u8| InputKey([n; 16]);
        for (n, reserves) in [(1, false), (2, true), (3, false)] {
            s.append(row(n, reserves)).await.unwrap();
        }
        // 1 was sent already, and is in flight with its sequence.
        s.mark_fed(BOOK, "a", 1, &[k(1)], 5).await.unwrap();
        // Two way outs are logged behind everything; a decided one is left out.
        for n in [4, 5, 6] {
            let mut r = row(n, false);
            r.overtakes = true;
            s.append(r).await.unwrap();
        }
        s.mark_decided(k(5), 1, Vec::new(), 9).await.unwrap();
        assert_eq!(
            refs(s.next_undecided_batch(10).await.unwrap()),
            vec![1, 4, 6, 2, 3],
            "in flight, then the way outs in arrival order, then reservations, then the rest"
        );
        assert_eq!(
            s.next_undecided().await.unwrap().map(|r| r.new.op_ref.0[0]),
            Some(1)
        );
        // Once the row in flight is given back, the way out is first.
        s.unfeed(BOOK, "a", 1, 1).await.unwrap();
        assert_eq!(refs(s.next_undecided_batch(2).await.unwrap()), vec![4, 6]);
    }

    /// `T-038-03` (`DEC-27` (d)): one holder of a partition's feed lease at a time; its epoch
    /// rises on every change of holder, never on a renewal; a stale holder's mark is fenced and
    /// marks nothing; feed sequences are gapless, kept by every resend, and the rows in flight
    /// come back first, in their sequence's order.
    #[tokio::test]
    async fn t_038_03_the_feed_lease_fences_and_sequences_are_gapless() {
        use crate::feed::BOOK;
        let s = MemStore::new(Duration::from_secs(1));
        let long = Duration::from_secs(60);
        assert_eq!(s.try_feed(BOOK, "a", long).await.unwrap(), Some(1));
        assert_eq!(
            s.try_feed(BOOK, "a", long).await.unwrap(),
            Some(1),
            "renewed"
        );
        assert_eq!(s.try_feed(BOOK, "b", long).await.unwrap(), None);
        assert!(s.feed_live(BOOK).await.unwrap());
        for (n, reserves) in [(1, false), (2, true), (3, false), (4, true)] {
            s.append(row(n, reserves)).await.unwrap();
        }
        let refs = |rows: &[Row]| rows.iter().map(|r| r.new.op_ref.0[0]).collect::<Vec<_>>();
        let seqs = |rows: &[Row]| rows.iter().map(|r| r.feed_seq).collect::<Vec<_>>();
        // `a` sends 2, 4 and 1 (the forwarder's order): sequences 1, 2, 3.
        let k = |n: u8| InputKey([n; 16]);
        let fed = s
            .mark_fed(BOOK, "a", 1, &[k(2), k(4), k(1)], 7)
            .await
            .unwrap();
        assert_eq!(seqs(&fed), vec![Some(1), Some(2), Some(3)]);
        assert!(fed.iter().all(|r| r.status == Status::Forwarded));
        // A stale epoch, or another holder, marks nothing.
        assert!(
            s.mark_fed(BOOK, "a", 2, &[k(3)], 8)
                .await
                .unwrap_err()
                .is_fenced()
        );
        assert!(
            s.mark_fed(BOOK, "b", 1, &[k(3)], 8)
                .await
                .unwrap_err()
                .is_fenced()
        );
        assert_eq!(s.get(k(3)).await.unwrap().unwrap().feed_seq, None);
        // `a` lets go: `b` takes the lease under a new epoch, and `a` is fenced.
        s.release_feed(BOOK, "a").await.unwrap();
        assert!(!s.feed_live(BOOK).await.unwrap());
        assert_eq!(s.try_feed(BOOK, "b", long).await.unwrap(), Some(2));
        assert_eq!(s.try_feed(BOOK, "a", long).await.unwrap(), None);
        assert!(
            s.mark_fed(BOOK, "a", 1, &[k(3)], 9)
                .await
                .unwrap_err()
                .is_fenced()
        );
        // In flight first, by sequence; then the fresh rows, reservations first.
        let next = s.next_undecided_batch(10).await.unwrap();
        assert_eq!(refs(&next), vec![2, 4, 1, 3]);
        // `b` resends them: each keeps its sequence, and the fresh one gets the next.
        let fed = s
            .mark_fed(BOOK, "b", 2, &[k(2), k(4), k(1), k(3)], 9)
            .await
            .unwrap();
        assert_eq!(seqs(&fed), vec![Some(1), Some(2), Some(3), Some(4)]);
        // A decided row gets no sequence.
        s.append(row(5, false)).await.unwrap();
        s.mark_decided(k(5), 1, Vec::new(), 10).await.unwrap();
        let fed = s.mark_fed(BOOK, "b", 2, &[k(5)], 10).await.unwrap();
        assert_eq!(seqs(&fed), vec![None]);
        // Rows that certainly did not run give their sequences back: they return to the queue
        // without one, and the next row sent takes the first of them again. Only the holder can.
        assert!(s.unfeed(BOOK, "a", 1, 3).await.unwrap_err().is_fenced());
        s.unfeed(BOOK, "b", 2, 3).await.unwrap();
        assert_eq!(s.get(k(1)).await.unwrap().unwrap().feed_seq, None);
        assert_eq!(s.get(k(4)).await.unwrap().unwrap().feed_seq, Some(2));
        let next = s.next_undecided_batch(10).await.unwrap();
        assert_eq!(
            refs(&next),
            vec![2, 4, 1, 3],
            "in flight, then the queue again"
        );
        let fed = s.mark_fed(BOOK, "b", 2, &[k(3)], 11).await.unwrap();
        assert_eq!(seqs(&fed), vec![Some(3)]);
        // A lapsed lease, taken again by its own holder, is a new epoch too.
        assert_eq!(
            s.try_feed(BOOK, "b", Duration::ZERO).await.unwrap(),
            Some(2)
        );
        assert_eq!(s.try_feed(BOOK, "b", long).await.unwrap(), Some(3));
    }

    /// `T-038-10`: the verifier copy keeps what the book answered and forgets a credential the
    /// book says is gone.
    #[tokio::test]
    async fn t_038_10_the_verifier_copy_keeps_and_forgets() {
        let s = MemStore::new(Duration::from_secs(1));
        let body = crate::boundary::CredentialBody {
            identity: "did:aledgent:id:x".into(),
            kind: "person".into(),
            scheme: "api-key".into(),
            verifier: "ab".repeat(32),
        };
        assert_eq!(s.copied_verifier("c").await.unwrap(), None);
        s.copy_verifier("c", Some(&body), 1).await.unwrap();
        assert_eq!(s.copied_verifier("c").await.unwrap(), Some(body));
        s.copy_verifier("c", None, 2).await.unwrap();
        assert_eq!(s.copied_verifier("c").await.unwrap(), None);
    }
}
