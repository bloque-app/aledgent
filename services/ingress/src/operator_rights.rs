// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Who was given the operator rights nobody should hold unseen (`T-018-15`, `REQ-OS-1`, `REQ-AT-3`):
//! to resolve operations, and to freeze and unfreeze accounts.
//!
//! The signals carry, per right, how many operator grants give it: each one that can be used now, and
//! each one given in the last day even if it was revoked or lapsed since ([`KEPT`]), so that a grant
//! made and taken back between two reads is still seen. Counts only: never who holds one.
//!
//! The source is the received-log, which every grant and revocation passes through, so ingress counts
//! them by itself and no core host has to change. **A book's founding grants are not in the log.** A
//! deployment reads those in its chainspec (`ops/runbooks/release/operator-rights.md`).
//!
//! Every read takes the rows logged since the last one, and [`OVERLAP`] rows before them: a row's
//! number is given before the row can be read, so a lower one can appear after a higher one. Taking a
//! row twice changes nothing. A replica's first reads go through the whole log, for two seconds each.
//! Until it has read it all, or when a row cannot be read, there is **no** count, which pages on its
//! own (`AledgentOperatorRightsNotCounted`): a count that may be short is never shown as one.

use std::collections::{BTreeMap, BTreeSet};

use ledger_core::account::Time;
use tokio::time::{Instant, timeout_at};

use crate::boundary::{CoreReply, Outcome};
use crate::query::OperatorRightBody;
use crate::store::{OperatorRow, Store};
pub use crate::walk::OVERLAP;
use crate::walk::{Step, Walk, deadline};
use crate::wire::{CommandBody, OperatorCommand, OperatorOpKindBody};

/// How long after it was given a grant is counted, whatever became of it: a day.
pub const KEPT: Time = 86_400_000;
/// The rows of the log one query covers.
const SPAN: u64 = 100_000;

/// The rights counted, by the name each has on the wire.
pub const RIGHTS: [(OperatorOpKindBody, &str); 3] = [
    (OperatorOpKindBody::ResolveOperation, "resolve_operation"),
    (OperatorOpKindBody::FreezeAccount, "freeze_account"),
    (OperatorOpKindBody::UnfreezeAccount, "unfreeze_account"),
];

/// A grant that gives at least one of [`RIGHTS`].
#[derive(Clone, Debug)]
struct Given {
    rights: Vec<&'static str>,
    at: Time,
    expires: Option<Time>,
}

/// What the log said so far.
#[derive(Debug, Default)]
struct Seen {
    /// Every row up to this one was read, and will not change.
    settled: u64,
    given: BTreeMap<String, Given>,
    revoked: BTreeSet<String>,
}

/// A row that cannot be read.
#[derive(Debug)]
struct Unreadable;

impl Seen {
    /// Take one row. Rows can come in any order, and more than once.
    fn take(&mut self, row: &OperatorRow) -> Result<(), Unreadable> {
        let Some((reply, at)) = &row.decided else {
            return Ok(());
        };
        // Only a grant or a revocation is read further, so that no other command, whatever version
        // wrote it, can stop the count.
        let body: serde_json::Value = serde_json::from_slice(&row.body).map_err(|_| Unreadable)?;
        if body["command"] != "operator"
            || (body["op"] != "grant_operator" && body["op"] != "revoke_operator")
        {
            return Ok(());
        }
        let reply: CoreReply = serde_json::from_slice(reply).map_err(|_| Unreadable)?;
        let Outcome::Decided { result, .. } = reply.outcome else {
            return Ok(());
        };
        let body: CommandBody = serde_json::from_value(body).map_err(|_| Unreadable)?;
        match body {
            CommandBody::Operator(OperatorCommand::GrantOperator(g)) => {
                let rights: Vec<_> = RIGHTS
                    .iter()
                    .filter(|(kind, _)| g.kinds.contains(kind))
                    .map(|(_, name)| *name)
                    .collect();
                if !rights.is_empty() {
                    let given = Given {
                        rights,
                        at: *at,
                        expires: g.expires,
                    };
                    self.given.insert(result.grant.ok_or(Unreadable)?, given);
                }
            }
            CommandBody::Operator(OperatorCommand::RevokeOperator { grant, .. }) => {
                self.revoked.insert(grant);
            }
            _ => {}
        }
        Ok(())
    }

    /// The count per right at `now`, each right named even at zero.
    fn count(&self, now: Time) -> Box<[OperatorRightBody]> {
        let counted = |id: &String, g: &Given| {
            let usable = !self.revoked.contains(id) && g.expires.is_none_or(|t| now < t);
            usable || now.saturating_sub(g.at) < KEPT
        };
        RIGHTS
            .iter()
            .map(|(_, right)| OperatorRightBody {
                right: (*right).to_owned(),
                grants: self
                    .given
                    .iter()
                    .filter(|(id, g)| g.rights.contains(right) && counted(id, g))
                    .count() as u64,
            })
            .collect()
    }
}

/// One replica's count ([module documentation](self)).
#[derive(Debug, Default)]
pub struct OperatorRights(tokio::sync::Mutex<Seen>);

impl OperatorRights {
    /// The count at `now`, or `None` when it cannot be told: the log is not read to its head yet, the
    /// store does not answer, or a row cannot be read.
    pub async fn read<S: Store>(&self, store: &S, now: Time) -> Option<Box<[OperatorRightBody]>> {
        self.read_by(store, now, deadline()).await
    }

    /// [`OperatorRights::read`], answered by `deadline`: no count if it is not done by then. What
    /// was read is kept for the next.
    pub(crate) async fn read_by<S: Store>(
        &self,
        store: &S,
        now: Time,
        deadline: Instant,
    ) -> Option<Box<[OperatorRightBody]>> {
        // Dropping the walk at any of its waits leaves what it has taken whole.
        timeout_at(deadline, self.count(store, now, deadline))
            .await
            .ok()
            .flatten()
    }

    async fn count<S: Store>(
        &self,
        store: &S,
        now: Time,
        deadline: Instant,
    ) -> Option<Box<[OperatorRightBody]>> {
        let mut seen = self.0.lock().await;
        let head = store.log_head().await.ok()?;
        if head < seen.settled {
            // The log is shorter than what was read of it: another log, or an earlier copy of it.
            *seen = Seen::default();
        }
        let mut walk = Walk::new(seen.settled, head, SPAN, deadline);
        loop {
            let (at, to) = match walk.step() {
                Step::Read(at, to) => (at, to),
                Step::Done => break,
                Step::Late => return None,
            };
            for row in store.operator_rows(at, to).await.ok()? {
                if row.decided.is_none() {
                    walk.again(row.seq);
                }
                if seen.take(&row).is_err() {
                    tracing::error!(
                        seq = row.seq,
                        "an operator command in the log cannot be read"
                    );
                    return None;
                }
            }
            seen.settled = seen.settled.max(walk.passed(to));
        }
        Some(seen.count(now))
    }
}
