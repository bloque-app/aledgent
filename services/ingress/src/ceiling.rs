// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! The most holds open at once (`REQ-CS-12`, amendment 0049): a new `reserve` or `withdraw` is
//! refused while as many holds are open as the deployment allows.
//!
//! **The store keeps one row for each open hold**, over every copy. The append of a hold counts them and
//! adds its own in one transaction ([`Store::append_hold`]), so requests that arrive together never pass
//! the ceiling between them. The rows are at least what the core has open, never less:
//!
//! - **A row leaves only on proof**: the core answers that its operation is terminal (`Settled`,
//!   `Released` or `Rejected`, which no operation leaves, `INV-21`), or the log has the core's refusal of
//!   it. No time frees a place, and neither does an answer that is not one: a core that is silent, that
//!   no longer takes the caller, or that does not know the operation. One in `Needs-Review`, `Orphaned`
//!   or `Final` is open.
//! - **A withdrawal in review that was never submitted stays open and takes no place**, three of them at
//!   most ([`places`]). The core takes a first submission from `Reserved` only, so from review none is taken
//!   any more. The log must be
//!   whole and show that there was none ([`never_submitted`]), no notification of the core may say that the
//!   settlement layer had it ([`whole`]), and the core must have said lately that it is in review.
//! - **What this version did not let in is found in the log** ([`Store::read_open_holds`]): read from
//!   where it was last read, every [`EVERY`], at every start and before a refusal. **No hold gets in
//!   through a copy that has not read it once since it started.**
//! - **The core's notifications are read whole** ([`whole`]) when the log was never read, and while the
//!   core cannot be asked about some hold: every change of state leaves one (`REQ-EV-1`), delivered or
//!   not, and [`Core::outbox`] gives them all, whoever opened the operation and by whatever route. They
//!   are ordered by a hash, so there is no point to go on from, and a request never waits for it but at
//!   a first start.
//!
//! **Who asks.** The core answers for an operation to who opened it, so each is asked as the caller its
//! row of the log has.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use ledger_core::Refusal;
use ledger_core::account::Time;
use ledger_core::id::OperationId;
use ledger_core::lifecycle::table::State;
use ledger_kernel::posting::OperationRef;
use tokio::sync::watch;
use tokio::time::{Instant, timeout, timeout_at};

use crate::boundary::{CallerBody, Core, CoreReply, InputKey, Outcome, Query, QueryReply};
use crate::pass_through::key_of;
use crate::service::Shared;
use crate::store::{
    HoldRefusal, HoldRefused, HoldsLearnt, HoldsTurn, OpenHold, Status, Store, StoreError, places,
};
use crate::wire::CommandBody;

/// The longest a new hold waits for its turn and for the open ones together.
pub const WAIT: Duration = Duration::from_secs(5);

/// How often the log is read and every open hold asked about.
pub const EVERY: Duration = Duration::from_secs(60);

/// The least time between two reads of all the notifications for a hold the core does not answer for.
const WHOLE_EVERY: Duration = Duration::from_secs(600);

/// And, for whatever reason, at least this many times what the last one took.
const WHOLE_REST: u32 = 20;

/// The longest a page of notifications, or an answer about one hold, is waited for outside a request.
const ANSWER: Duration = Duration::from_secs(30);

/// The states of a withdrawal before its submission.
const BEFORE: [State; 3] = [State::Received, State::Accepted, State::Reserved];

/// Read the log from where it was last read, or, if it never was, the notifications whole. After it the
/// store has every hold that was open when it began. `true` if they were read whole.
pub async fn read<S: Store, C: Core>(store: &S, core: &C, now: Time) -> Result<bool, String> {
    if store
        .read_open_holds(now)
        .await
        .map_err(|e| e.to_string())?
    {
        return Ok(false);
    }
    whole(store, core, now, &[]).await?;
    Ok(true)
}

/// Read all the core's notifications: an operation with one of `Reserved` and none of a terminal state is
/// an open hold. To those are added the holds in the log that the core has not decided.
///
/// `unsubmitted` are the holds in review whose submission the log does not have ([`never_submitted`]). One with a
/// notification of any state but those before a submission, and review, is not taken for one. That is a
/// second look and not the proof: the core leaves one of `Submitted` when the settlement adapter takes a
/// submission in, not before.
pub async fn whole<S: Store, C: Core>(
    store: &S,
    core: &C,
    now: Time,
    unsubmitted: &[InputKey],
) -> Result<(), String> {
    let from = Instant::now();
    // The log first, always. A hold decided before this read is in the notifications, which are read
    // after it, and one not decided at this read is here, whatever becomes of it during the walk. The
    // other way round, a hold decided between the two reads would be in neither. One logged after it has
    // a higher number, or is not decided: the next read of the log has it.
    let logged = store.holds_logged().await.map_err(|e| e.to_string())?;
    let (mut held, mut ended) = (BTreeMap::new(), BTreeSet::new());
    let (mut reviewed, mut moved) = (BTreeSet::new(), BTreeSet::new());
    let mut notifications = 0;
    let mut cursor: Option<String> = None;
    loop {
        let page = timeout(ANSWER, core.outbox(cursor.as_deref(), false, now))
            .await
            .map_err(|_| "the core does not answer in time".to_owned())?
            .map_err(|e| format!("the core does not answer: {e:?}"))?;
        notifications += page.items.len();
        for item in page.items {
            let n = item.notification;
            let reserved = n.state == State::Reserved.name();
            if !n.terminal && !reserved && unsubmitted.is_empty() {
                continue;
            }
            let op = key_of(&n.operation_reference)
                .ok_or("a notification names no operation reference")?;
            if n.state == State::NeedsReview.name() {
                reviewed.insert(op);
            } else if !BEFORE.iter().any(|s| n.state == s.name()) && unsubmitted.contains(&op) {
                moved.insert(op);
            }
            if !n.terminal && !reserved {
                continue;
            }
            if n.terminal {
                ended.insert(op);
            } else {
                held.insert(op, item.created_at);
            }
        }
        match page.next {
            None => break,
            Some(next) if cursor.as_ref().is_none_or(|c| next > *c) => cursor = Some(next),
            Some(_) => return Err("the core's outbox does not go forward".into()),
        }
    }
    held.retain(|op, _| !ended.contains(op));
    let mut open: Vec<(InputKey, Time)> = held.into_iter().collect();
    open.extend(logged.undecided);
    let kept = store.open_holds().await.map_err(|e| e.to_string())?;
    let gone = kept.into_iter().map(|h| h.op_ref);
    let learnt = HoldsLearnt {
        ended: gone.filter(|op| ended.contains(op)).collect(),
        open,
        answered: Vec::new(),
        unsubmitted: unsubmitted
            .iter()
            .filter(|op| reviewed.contains(op) && !moved.contains(op))
            .copied()
            .collect(),
        through: Some(logged.through),
    };
    tracing::info!(
        notifications,
        open = learnt.open.len(),
        ended = learnt.ended.len(),
        ms = u64::try_from(from.elapsed().as_millis()).unwrap_or(u64::MAX),
        "the core's notifications were read whole for the open holds"
    );
    store
        .update_open_holds(learnt, now)
        .await
        .map_err(|e| e.to_string())
}

/// Whether the log shows that the withdrawal `op_ref`, which the core said is in review, was never
/// submitted: it has every input the core decided since, up to one taken in after `since`, when it was first
/// seen in review, and no submission of it but those the core refused. One not decided, a number missing or
/// a log restored to an earlier point do not show it.
pub async fn never_submitted<S: Store>(
    store: &S,
    op_ref: InputKey,
    since: Time,
) -> Result<bool, StoreError> {
    let Some(row) = store.get(op_ref).await? else {
        return Ok(false);
    };
    let command = serde_json::from_slice::<CommandBody>(&row.new.body);
    if !matches!(command, Ok(CommandBody::Withdraw(_))) {
        return Ok(false);
    }
    let logged = store.submissions_logged(op_ref).await?;
    let none = |(body, reply): &(Vec<u8>, Option<Vec<u8>>)| match serde_json::from_slice::<
        CommandBody,
    >(body)
    {
        Ok(CommandBody::SubmitOutbound(s)) => {
            key_of(&s.operation).is_some_and(|op| op != op_ref) || refused(reply.as_deref())
        }
        Ok(_) => true,
        Err(_) => false,
    };
    Ok(logged.complete && logged.last > since && logged.maybe.iter().all(none))
}

/// Whether `reply` is the core's refusal.
fn refused(reply: Option<&[u8]>) -> bool {
    let reply = reply.and_then(|b| serde_json::from_slice::<CoreReply>(b).ok());
    matches!(reply.map(|r| r.outcome), Some(Outcome::Refused { .. }))
}

/// How one hold stands.
enum Standing {
    /// Open, and whether it is in `Needs-Review`.
    Open { in_review: bool },
    /// Terminal, or refused by the core.
    Ended,
    /// Not known: it counts as open.
    Unanswered,
}

async fn standing<S: Store, C: Core>(
    store: &S,
    core: &C,
    op_ref: InputKey,
    now: Time,
) -> Result<Standing, StoreError> {
    let Some(row) = store.get(op_ref).await? else {
        return Ok(Standing::Unanswered);
    };
    if row.status != Status::Decided {
        return Ok(Standing::Open { in_review: false });
    }
    if refused(row.core_reply.as_deref()) {
        return Ok(Standing::Ended);
    }
    let Some(caller) = row.new.caller else {
        return Ok(Standing::Unanswered);
    };
    let caller = CallerBody {
        principal: caller.principal,
        credential: caller.credential,
        on_behalf_of: caller.on_behalf_of,
    };
    let query = Query::Operation {
        reference: OperationId::from_ref(OperationRef(op_ref.0)).to_did(),
    };
    let answer = timeout(ANSWER, core.query(&caller, &query, now)).await;
    Ok(match answer {
        // An operation with no state is not one that ended: a hold always has one.
        Ok(Ok(QueryReply::Operation(o))) => match o.state {
            Some(_) if o.terminal => Standing::Ended,
            Some(s) => Standing::Open {
                in_review: s == State::NeedsReview.name(),
            },
            None => Standing::Unanswered,
        },
        Ok(Ok(QueryReply::Refused { error })) => {
            if error != Refusal::DecisionUnavailable {
                tracing::warn!(%error, "the core does not answer who opened a hold: it counts as open");
            }
            Standing::Unanswered
        }
        _ => Standing::Unanswered,
    })
}

/// What the core answered of the open holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Asked {
    /// Those still open, or not known to have ended.
    pub open: Vec<OpenHold>,
    /// Of which in `Needs-Review`.
    pub in_review: Vec<InputKey>,
    /// Of which the core did not answer for.
    pub unanswered: u64,
}

/// Ask about every open hold, and take those that ended out of the store.
pub async fn ask<S: Store, C: Core>(store: &S, core: &C, now: Time) -> Result<Asked, StoreError> {
    let mut asked = Asked::default();
    let mut learnt = HoldsLearnt::default();
    for mut hold in store.open_holds().await? {
        match standing(store, core, hold.op_ref, now).await? {
            Standing::Ended => {
                learnt.ended.push(hold.op_ref);
                continue;
            }
            Standing::Open { in_review } => {
                learnt.answered.push((hold.op_ref, in_review));
                hold.answered_at = now.max(hold.answered_at);
                hold.unsubmitted &= in_review;
                if in_review {
                    asked.in_review.push(hold.op_ref);
                }
            }
            Standing::Unanswered => asked.unanswered += 1,
        }
        asked.open.push(hold);
    }
    store.update_open_holds(learnt, now).await?;
    Ok(asked)
}

/// Take the turn, for the time left until `by`.
pub async fn turn<S: Store>(store: &S, by: Instant) -> Result<HoldsTurn, HoldRefusal> {
    let left = by.saturating_duration_since(Instant::now());
    store.holds_turn(left).await.map_err(|e| {
        tracing::error!(error = %e, "no turn to let a hold in: refused");
        HoldRefusal::of(HoldRefused::NotCounted)
    })
}

/// Wait until this copy has read the open holds since it started.
pub async fn known(mut known: watch::Receiver<bool>, by: Instant) -> Result<(), HoldRefusal> {
    match timeout_at(by, known.wait_for(|k| *k)).await {
        Ok(Ok(_)) => Ok(()),
        _ => {
            tracing::error!("the open holds were not read yet since the start: a hold is refused");
            Err(HoldRefusal::of(HoldRefused::NotCounted))
        }
    }
}

/// Whether a place is left under `ceiling`, or why there is none. The core is asked only when the store
/// has as many as the ceiling.
pub async fn place<S: Store, C: Core>(
    store: &S,
    core: &C,
    ceiling: u32,
    now: Time,
    by: Instant,
) -> Result<(), HoldRefusal> {
    let ceiling = u64::from(ceiling);
    let left = async {
        read(store, core, now).await?;
        let open = store.open_holds().await.map_err(|e| e.to_string())?;
        if places(&open, now) < ceiling {
            return Ok(None);
        }
        let asked = ask(store, core, now).await.map_err(|e| e.to_string())?;
        Ok::<_, String>(Some(asked).filter(|a| places(&a.open, now) >= ceiling))
    };
    let full = timeout_at(by, left)
        .await
        .unwrap_or_else(|_| Err("not in time".into()))
        .map_err(|e| {
            tracing::error!(error = %e, "the open holds are not known: a hold is refused");
            HoldRefusal::of(HoldRefused::NotCounted)
        })?;
    let Some(full) = full else {
        return Ok(());
    };
    tracing::warn!(
        open = full.open.len(),
        in_review = full.in_review.len(),
        unanswered = full.unanswered,
        ceiling,
        "as many holds are open as the deployment allows: a hold is refused"
    );
    let since = full.open.iter().map(|h| h.since).min();
    Err(HoldRefusal {
        why: match full.unanswered {
            0 => HoldRefused::Full,
            _ => HoldRefused::NotCounted,
        },
        in_review: !full.in_review.is_empty(),
        open_for: since.map(|t| now.saturating_sub(t)),
    })
}

/// Reads the open holds every [`EVERY`], for as long as a copy runs.
#[derive(Debug, Default)]
pub struct Reader {
    /// When the notifications were last read whole, and how long it took.
    whole: Option<(Instant, Duration)>,
    /// The holds in review, and when each was first seen there.
    in_review: BTreeMap<InputKey, Time>,
}

impl Reader {
    /// Read the log, ask about every open hold and, if the core did not answer for one or one in review seems
    /// never to have been submitted, read the notifications whole. `known` is raised once the log is read: a hold may then get in.
    pub async fn pass<S: Store, C: Core>(
        &mut self,
        store: &S,
        core: &C,
        now: Time,
        known: &watch::Sender<bool>,
    ) -> Result<(), String> {
        let from = Instant::now();
        if read(store, core, now).await? {
            self.rest(from);
        }
        known.send_replace(true);
        let asked = ask(store, core, now).await.map_err(|e| e.to_string())?;
        self.in_review.retain(|op, _| asked.in_review.contains(op));
        let mut unsubmitted = Vec::new();
        for op in asked.in_review {
            let since = *self.in_review.entry(op).or_insert(now);
            let shown = asked.open.iter().any(|h| h.op_ref == op && h.unsubmitted);
            // The core said before this read of the log that it is in review, so no submission is taken
            // after it.
            if !shown
                && never_submitted(store, op, since)
                    .await
                    .map_err(|e| e.to_string())?
            {
                unsubmitted.push(op);
            }
        }
        let from = Instant::now();
        if (asked.unanswered > 0 && self.rested(WHOLE_EVERY))
            || (!unsubmitted.is_empty() && self.rested(Duration::ZERO))
        {
            let read = whole(store, core, now, &unsubmitted).await;
            self.rest(from);
            read?;
        }
        Ok(())
    }

    fn rest(&mut self, from: Instant) {
        self.whole = Some((Instant::now(), from.elapsed()));
    }

    /// Whether the last read of all the notifications was `every` ago, and [`WHOLE_REST`] times what it took.
    fn rested(&self, every: Duration) -> bool {
        self.whole
            .is_none_or(|(at, took)| at.elapsed() >= every.max(took * WHOLE_REST))
    }
}

/// The task of a copy that has a ceiling.
pub(crate) async fn reader<S: Store, C: Core>(shared: Arc<Shared<S, C>>) {
    let mut reader = Reader::default();
    loop {
        let now = shared.clock.now();
        let pass = reader.pass(&shared.store, &shared.core, now, &shared.holds_known);
        let wait = match pass.await {
            Ok(()) => EVERY,
            Err(e) => {
                tracing::warn!(error = %e, "the open holds were not read; trying again");
                // Until the first one ends well, no hold gets in.
                if *shared.holds_known.borrow() {
                    EVERY
                } else {
                    shared.config.retry_max
                }
            }
        };
        tokio::time::sleep(wait).await;
    }
}
