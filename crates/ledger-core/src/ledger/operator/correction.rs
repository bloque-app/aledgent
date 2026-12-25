// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! `match_correction` (`F-013`, `REQ-RC-8`, `REQ-PR-5`, `REQ-OS-2`, `US-K1`, amendment 0047): a
//! payment that became final after its withdrawal was released, matched with the redemption that
//! corrected it, so that the comparison with the settlement layer counts the two together.
//!
//! **It moves nothing.** No balance, no posting and no operation's state changes; the matched
//! redemption's posting is counted with the operation that was paid, in the one sum the comparison
//! reads (`State::held_by_operation`).
//!
//! **Two persons agree on the same facts, and the book bears them out.** The first one's command
//! records a proposal; a second, distinct person's, naming the same operation, record, redemption
//! and reservation, makes the match, for good. Every condition is checked against the book's own
//! records at both commands (`State::correction_facts`, and 10 and 11 here), and nobody can
//! override one. Any other combination of the four replaces the proposal, and one whose person no
//! longer holds the right is void: the second command then stands as a new proposal.
//!
//! It is a command from [`CORRECTION_MATCHES`] on: before it, it is `ERR-MalformedCommand` and
//! recorded nowhere, as an unknown command is.

use alloc::boxed::Box;
use alloc::collections::BTreeSet;
use alloc::vec;
use alloc::vec::Vec;

use ledger_kernel::store::LeafStore;
use ledger_kernel::vault::VaultBackend;

use super::digest;
use crate::audit::{AuditSubject, Justification};
use crate::authority::AuthorityUsed;
use crate::id::OperationId;
use crate::identity::IdentityKind;
use crate::ledger::{Accepted, Ctx, Ledger};
use crate::operator::{
    CORRECTION_MATCHES, Correction, CorrectionFacts, CorrectionMatch, Incident, IncidentKind,
    MatchRequest, OperatorOpKind, OpsWrite, ProposedMatch,
};
use crate::principal::{Principal, resolve};
use crate::refusal::Refusal;
use crate::state::{Command, Write};

/// What `match_correction` answers (`REQ-RC-8`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MatchReply {
    /// Whether the match was made. If not, it is proposed, and waits for a second person.
    pub matched: bool,
    /// What the book's records say about it: the asset and amount, the accounts, who made the
    /// redemption and the capture, and how the withdrawal was released.
    pub facts: CorrectionFacts,
}

/// The proposal the second command agrees to, if it does.
type Agreed = Option<ProposedMatch>;

impl<S: LeafStore, V: VaultBackend> Ledger<S, V> {
    /// `match_correction` (SPEC §8.1, `REQ-RC-8`, `AC-K1.7`, `AC-K1.8`, `AC-J3.3`). See the module
    /// documentation.
    pub fn match_correction(
        &mut self,
        ctx: &Ctx,
        request: MatchRequest,
        justification: &[u8],
    ) -> Result<Accepted<MatchReply>, Refusal> {
        let top = self.enter(|| crate::call::Call::MatchCorrection {
            ctx: *ctx,
            request,
            justification: justification.to_vec(),
        });
        // 1. A command only from its rules version on.
        if self.generation() < CORRECTION_MATCHES {
            self.cancel(top);
            return Err(Refusal::MalformedCommand);
        }
        #[allow(clippy::redundant_closure_call)]
        let r: Result<Accepted<MatchReply>, Refusal> = (|| {
            let p = resolve(&self.state, &ctx.caller)?;
            let d = digest("match_correction", &p, justification, |c| {
                c.bytes(request.op.as_bytes());
                c.bytes(&request.record.bytes());
                c.bytes(request.correction.as_bytes());
                c.opt(request.via, |c, v| {
                    c.bytes(v.as_bytes());
                });
            });
            // A repeat answers what the command answered: whether it made the match, and the facts,
            // which are records that do not change.
            if let Some(a) = self.replay(ctx, &p, &d, |r| r.op)? {
                let agreed = self
                    .state
                    .ops()
                    .matched(&request.op)
                    .filter(|m| m.reference == a.value)
                    .map(|m| m.proposed.reference);
                let mut facts = self.state.correction_facts(&request, false)?;
                facts.agrees_to = agreed;
                return Ok(Accepted {
                    value: MatchReply {
                        matched: agreed.is_some(),
                        facts,
                    },
                    record: a.record,
                    status: a.status,
                });
            }
            let command = Command::MatchCorrection;
            let mut subjects = vec![AuditSubject::Operation(request.op)];
            subjects.extend(request.uses().map(AuditSubject::Operation));
            let (used, j, mut facts, agreed) =
                match self.prepare_match(ctx, &p, &request, justification) {
                    Ok(x) => x,
                    Err(r) => return Err(self.refused(ctx, &p, command, subjects, r)),
                };
            let mut writes = Vec::new();
            let mut authorities = vec![used];
            match agreed {
                None => writes.push(Write::Ops(OpsWrite::ProposeMatch(Box::new(
                    ProposedMatch {
                        request,
                        reference: ctx.op,
                        by: used,
                        at: ctx.now,
                    },
                )))),
                Some(proposed) => {
                    authorities.push(proposed.by);
                    facts.agrees_to = Some(proposed.reference);
                    writes.push(Write::Ops(OpsWrite::Match(Box::new(CorrectionMatch {
                        proposed,
                        reference: ctx.op,
                        by: used,
                        at: ctx.now,
                    }))));
                    if !facts.released_without_proof {
                        // The proof said the payment could not take effect, and it is final.
                        writes.push(Write::Ops(OpsWrite::Incident(Incident::new(
                            IncidentKind::PaidAfterProof,
                            &request.op.to_ref().0,
                            Some(request.op),
                            ctx.now,
                        ))));
                    }
                }
            }
            subjects.push(AuditSubject::Correction(Box::new(facts)));
            let mut accounts = vec![facts.released_to];
            if facts.redeemed_from != facts.released_to {
                accounts.push(facts.redeemed_from);
            }
            self.commit_operator_as(
                ctx,
                &p,
                d,
                command,
                authorities,
                j,
                accounts,
                subjects,
                writes,
                MatchReply {
                    matched: agreed.is_some(),
                    facts,
                },
            )
        })();
        self.leave(top, || crate::call::Summary::of(&r));
        r
    }

    /// Conditions 2 to 11 of amendment 0047, in their order, then the proposal on record: what the
    /// command relies on, what the book says, and the proposal it agrees to, if it agrees to one.
    fn prepare_match(
        &self,
        ctx: &Ctx,
        p: &Principal,
        request: &MatchRequest,
        justification: &[u8],
    ) -> Result<(AuthorityUsed, Justification, CorrectionFacts, Agreed), Refusal> {
        // 2. A person, with this command's own authority.
        if self
            .state
            .identity(&p.identity)
            .is_none_or(|i| i.kind() != IdentityKind::Person)
        {
            return Err(Refusal::NotAuthorised);
        }
        let (used, j) = self.frame(p, OperatorOpKind::MatchCorrection, justification, ctx.now)?;
        // 3 to 9. What the book's records say.
        let facts = self.state.correction_facts(request, true)?;
        // 10. The capture stands: not reversed, and nobody is about to.
        if let Some(via) = &request.via {
            let o = self
                .state
                .operations()
                .get(via)
                .ok_or(Refusal::EvidenceInsufficient)?;
            if self.reversed_already(&self.reversal_of(o)?)?
                || !self.open_reversals_of(via).is_empty()
            {
                return Err(Refusal::InvalidTransition);
            }
        }
        // 11. Each redemption and each reservation once.
        if request
            .uses()
            .any(|u| self.state.ops().corrects(&u).is_some())
        {
            return Err(Refusal::InvalidTransition);
        }
        let on_record = match self.state.ops().correction(&request.op) {
            Some(Correction::Proposed(first)) => Some(*first),
            _ => None,
        };
        // The same four, from somebody who still holds the right: this one agrees to it. Anything
        // else is a proposal of its own, and takes its place.
        let agreed = on_record.filter(|first| {
            first.request == *request
                && self.still_holds(&first.by, OperatorOpKind::MatchCorrection, ctx.now)
        });
        if agreed.is_some_and(|first| first.by.principal == used.principal) {
            return Err(Refusal::ApprovalRequired);
        }
        Ok((used, j, facts, agreed))
    }

    /// The reversals of `op` that are open now, among the ones recorded from
    /// [`CORRECTION_MATCHES`] on: approved or resolved, a reversal is over.
    pub(super) fn open_reversals_of(&self, op: &OperationId) -> BTreeSet<OperationId> {
        let open = |r: &&OperationId| {
            self.state
                .operations()
                .get(r)
                .is_some_and(|o| !o.state().is_terminal())
        };
        self.state
            .ops()
            .open_reversals(op)
            .filter(open)
            .copied()
            .collect()
    }
}
