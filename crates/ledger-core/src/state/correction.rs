// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! What the book's own records say about a late payment and its correction (`REQ-RC-8`, amendment
//! 0047): the facts of a match, read from the store and from nobody's word.
//!
//! Every read is by key, so the core Agent takes the command at any size of book. "After" is the
//! order of the postings (`REQ-PO-2`), which is total, never a comparison of times.

use ledger_kernel::posting::PostingKind;

use super::{Command, State};
use crate::asset::NonZeroMinor;
use crate::id::{AccountId, IdentityId, OperationId};
use crate::ledger::operator::ResolutionEvidence;
use crate::ledger::operator::evidence_digest;
use crate::lifecycle::keys::Evidence;
use crate::lifecycle::store::{Operation, TransitionRecord};
use crate::lifecycle::{KindClass, State as OpState};
use crate::operator::{CorrectionFacts, MatchRequest};
use crate::refusal::Refusal;
use crate::reservation::{Closing, Status};
use crate::settlement::EventKind;
use crate::settlement::store::counts;

/// The transition of `o` that appended its posting of `kind`, with that posting's sequence number.
fn posted(o: &Operation, kind: PostingKind) -> Option<(&TransitionRecord, u64)> {
    o.transitions()
        .iter()
        .find(|t| t.posting == Some(kind))
        .and_then(|t| Some((t, *t.postings.first()?)))
}

impl State {
    /// The facts of a match, or the refusal of the first condition that does not hold, in the
    /// order amendment 0047 lists them: 3 and 5 to 9. With `live`, the ones that depend on the
    /// book as it stands now are checked too: 4, that the operation is not matched, and in 5, that
    /// the record is of the instance the book is configured with. A repeat of an accepted command
    /// and an import read the facts without them. 10 and 11 are the command's
    /// (`Ledger::match_correction`).
    pub(crate) fn correction_facts(
        &self,
        r: &MatchRequest,
        live: bool,
    ) -> Result<CorrectionFacts, Refusal> {
        let no = Refusal::EvidenceInsufficient;
        // 3. An outbound leg, released.
        let o = self
            .operations
            .get(&r.op)
            .ok_or(Refusal::UnknownOperation)?;
        if o.class() != KindClass::Outbound || o.state() != OpState::Released {
            return Err(Refusal::InvalidTransition);
        }
        // 4. Matched once.
        if live && self.ops.matched(&r.op).is_some() {
            return Err(Refusal::InvalidTransition);
        }
        // 5. A record the comparison counts for this operation.
        let i = self.settlement.ingested(&r.record).ok_or(no)?;
        if !counts(i) || i.observation.kind != EventKind::Withdrawn || i.op != Some(r.op) {
            return Err(no);
        }
        if live
            && self
                .settlement
                .config()
                .is_none_or(|c| c.instance != r.record.instance)
        {
            return Err(no);
        }
        // 6. What was paid is what the release gave back.
        let paid = i.observation.movement.ok_or(no)?;
        let Some(Status::Closed(held, Closing::Released)) = self.reservations.status(&r.op) else {
            return Err(no);
        };
        if paid.asset != held.asset || paid.amount != held.amount.minor() {
            return Err(no);
        }
        let (release, released_at) = posted(o, PostingKind::Release).ok_or(no)?;
        // 7. A redemption under issuance authority.
        let (redeemed_by, redeemed_from, redeemed_at) =
            self.redemption(&r.correction, held.asset, held.amount)?;
        // 8. Of that asset and amount (above), after the release.
        if redeemed_at <= released_at {
            return Err(no);
        }
        // 9. From the account the release credited, directly or through one captured reservation.
        let released_to = held.payer.account;
        let captured_by = match r.via {
            None if redeemed_from == released_to => None,
            None => return Err(no),
            Some(via) => {
                let Some(Status::Closed(
                    v,
                    Closing::Captured {
                        destination,
                        cleared,
                    },
                )) = self.reservations.status(&via)
                else {
                    return Err(no);
                };
                let v_op = self.operations.get(&via).ok_or(no)?;
                let (_, reserved_at) = posted(v_op, PostingKind::Reserve).ok_or(no)?;
                let (capture, captured_at) = posted(v_op, PostingKind::Capture).ok_or(no)?;
                if v.payer.account != released_to
                    || v.asset != held.asset
                    || cleared != held.amount
                    || destination != redeemed_from
                    || reserved_at <= released_at
                    || captured_at <= reserved_at
                    || redeemed_at <= captured_at
                {
                    return Err(no);
                }
                Some(capture.authorities.first().ok_or(no)?.principal)
            }
        };
        Ok(CorrectionFacts {
            record: r.record,
            asset: held.asset,
            amount: held.amount.minor(),
            released_to,
            redeemed_from,
            redeemed_by,
            captured_by,
            released_without_proof: release.evidence
                == Evidence(evidence_digest(&r.op, &ResolutionEvidence::NoProof)),
            agrees_to: None,
        })
    }

    /// Who made the redemption `op`, from which account, and its posting's sequence number, if it
    /// is one under issuance authority of exactly `amount` of `asset`.
    fn redemption(
        &self,
        op: &OperationId,
        asset: crate::asset::AssetId,
        amount: NonZeroMinor,
    ) -> Result<(IdentityId, AccountId, u64), Refusal> {
        let no = Refusal::EvidenceInsufficient;
        let Some(record) = self.records.get(op) else {
            return Err(if self.operations.get(op).is_some() {
                no
            } else {
                Refusal::UnknownOperation
            });
        };
        let ([seq], Command::Redeem) = (record.postings.as_slice(), record.command) else {
            return Err(no);
        };
        let issuance = self.roles().ok_or(no)?.issuance;
        let p = self.journal.get(*seq).ok_or(no)?;
        let [a, b] = p.lines.as_slice() else {
            return Err(no);
        };
        let from = match (a.account == issuance, b.account == issuance) {
            (false, true) => a,
            (true, false) => b,
            _ => return Err(no),
        };
        if p.operation != *op
            || p.kind != PostingKind::Redeem
            || [a, b]
                .iter()
                .any(|l| l.asset != asset || l.amount != amount)
        {
            return Err(no);
        }
        let by = record.authorities.first().ok_or(no)?.principal;
        Ok((by, from.account, *seq))
    }
}
