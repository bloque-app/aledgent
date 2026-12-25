// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Unit tests of `match_correction` (`F-013`, `REQ-RC-8`, amendment 0047), over the real kernel and
//! the settlement store: a payment that becomes final after its withdrawal was released, corrected
//! by a redemption, and matched with it by two persons. The numbers in the section headings are the
//! amendment's list of tests.

use alloc::collections::BTreeSet;
use alloc::string::{String, ToString};

use super::operator::{WAYS_TO_LOSE_A_RIGHT, grant_kinds, holder, last_audit, revoke_all, staff};
use super::resolution::{
    ADAPTER, Layer, WINDOW, at, available, check, coordinate, evidence_cycle, funded_in, no_proof,
    record, settled_fx, signing_key, state_of, submit, withdrawn_in_review,
};
use super::*;
use crate::anchor::PositionCut;
use crate::audit::{AuditClass, AuditOutcome, AuditRecord, AuditSubject};
use crate::ledger::operator::{MatchReply, ResolutionEvidence, Resolve};
use crate::lifecycle::{Resolution, State as OpState};
use crate::operator::{
    CORRECTION_MATCHES, Correction, CorrectionFacts, IncidentKind, MatchRequest, OperatorOpKind,
};
use crate::settlement::{EventKind, FinalisedHead, KeyNonce};
use crate::state::State;

/// What was deposited, at position 0: the layer holds it for the book.
const DEPOSITED: u64 = 100;
/// What was withdrawn, given back, paid and redeemed.
const PAID: u64 = 30;

/// A book in which a withdrawal was released and its payment is final, at position 1.
struct Late {
    fx: Fx,
    owner: Caller,
    acct: AccountId,
    op: OperationId,
    first: Caller,
    second: Caller,
}

/// The holder of `DEPOSITED`, deposited at position 0, in a book at rules version `generation`.
fn deposited(generation: u64) -> (Fx, Caller, AccountId) {
    let mut fx = settled_fx();
    fx.ledger.set_generation(generation, false);
    let (owner, acct) = funded_in(&mut fx, 0, Custody::Delegated);
    let deposit = record(0, EventKind::Deposited, None, Some(acct), DEPOSITED);
    fx.ledger.record_observation(deposit, 5).unwrap();
    check(&mut fx, 0, true);
    assert_eq!(available(&fx, &acct), i128::from(DEPOSITED));
    (fx, owner, acct)
}

/// Two persons release `op` without proof.
fn release_without_proof(fx: &mut Fx, op: OperationId) {
    let one = staff(fx, &[OperatorOpKind::ResolveOperation]);
    let two = staff(fx, &[OperatorOpKind::ResolveOperation]);
    submit(fx, one, op, 0x01, 60);
    let mut layer = Layer {
        transaction: [0xEE; 32],
        found: crate::settlement::Fetched::default(),
    };
    evidence_cycle(fx, &mut layer, 70);
    no_proof(fx, one, op, 80).unwrap();
    assert_eq!(no_proof(fx, two, op, 90), Ok(OpState::Released));
}

/// The layer shows `amount` paid for `op` at position `seq`, final.
fn paid(fx: &mut Fx, seq: u64, op: OperationId, amount: u64) {
    let r = record(seq, EventKind::Withdrawn, Some(op), None, amount);
    fx.ledger.record_observation(r, 100).unwrap();
    check(fx, seq, true);
}

/// Two members of the staff who can match, each with its own grant.
fn matchers(fx: &mut Fx) -> (Caller, Caller) {
    let kind = [OperatorOpKind::MatchCorrection];
    (staff(fx, &kind), staff(fx, &kind))
}

fn late_at(generation: u64) -> Late {
    let (mut fx, owner, acct) = deposited(generation);
    let op = withdrawn_in_review(&mut fx, owner, acct, PAID);
    release_without_proof(&mut fx, op);
    paid(&mut fx, 1, op, PAID);
    fx.ledger.set_generation(CORRECTION_MATCHES, false);
    let (first, second) = matchers(&mut fx);
    Late {
        fx,
        owner,
        acct,
        op,
        first,
        second,
    }
}

fn late() -> Late {
    late_at(CORRECTION_MATCHES)
}

/// The issuer redeems `amount` from `source`, whose owner delegated that to it.
fn redeem(fx: &mut Fx, owner: Caller, source: AccountId, amount: u64, now: Time) -> OperationId {
    let issuer = fx.operator();
    fx.delegate(
        &owner,
        issuer.principal,
        source,
        &[OperationKind::Redeem],
        amount.max(PAID),
    );
    let ctx = at(fx.ctx(issuer), now);
    fx.ledger
        .redeem(&ctx, usd(), source, Minor::new(amount))
        .unwrap();
    ctx.op
}

/// A reservation of `reserved` on `payer`, of which `cleared` is captured into a new account:
/// the reservation, and the account with its owner.
fn moved(
    fx: &mut Fx,
    owner: Caller,
    payer: AccountId,
    (reserved, cleared): (u64, u64),
    now: Time,
) -> (OperationId, Caller, AccountId) {
    let to_owner = fx.person();
    let to = fx.account(&to_owner, Custody::Delegated);
    let ctx = at(fx.ctx(owner), now);
    fx.ledger
        .reserve(&ctx, payer, usd(), Minor::new(reserved))
        .unwrap();
    fx.ledger
        .capture(&at(ctx, now + 1), to, Minor::new(cleared))
        .unwrap();
    (ctx.op, to_owner, to)
}

impl Late {
    /// The correction made directly from the account the release credited.
    fn direct(&mut self) -> MatchRequest {
        let correction = redeem(&mut self.fx, self.owner, self.acct, PAID, 110);
        self.request(correction, None)
    }

    /// The correction made through a captured reservation.
    fn through(&mut self) -> MatchRequest {
        let (via, to_owner, to) = moved(&mut self.fx, self.owner, self.acct, (PAID, PAID), 104);
        let correction = redeem(&mut self.fx, to_owner, to, PAID, 110);
        self.request(correction, Some(via))
    }

    fn request(&self, correction: OperationId, via: Option<OperationId>) -> MatchRequest {
        MatchRequest {
            op: self.op,
            record: coordinate(1),
            correction,
            via,
        }
    }

    fn ask(&mut self, who: Caller, r: MatchRequest, now: Time) -> Result<MatchReply, Refusal> {
        ask(&mut self.fx, who, r, now)
    }

    /// Both persons, one after the other: the match is made.
    fn matched(&mut self, r: MatchRequest) -> MatchReply {
        let (first, second) = (self.first, self.second);
        assert!(!self.ask(first, r, 120).unwrap().matched);
        let reply = self.ask(second, r, 130).unwrap();
        assert!(reply.matched);
        reply
    }

    /// `who`'s command is refused with `refusal`, and changes nothing but the audit trail.
    fn refuses(&mut self, who: Caller, r: MatchRequest, refusal: Refusal, what: &str) {
        let before = self.fx.ledger.state().all_leaves();
        assert_eq!(self.ask(who, r, 125), Err(refusal), "{what}");
        assert!(
            self.fx.ledger.state().all_leaves() == before,
            "{what}: the book changed"
        );
        let audit = last_audit(&self.fx);
        assert_eq!(audit.outcome, AuditOutcome::Refused(refusal), "{what}");
    }

    /// Both persons are refused with `refusal`.
    fn refused(&mut self, r: MatchRequest, refusal: Refusal, what: &str) {
        self.refuses(self.first, r, refusal, what);
        self.refuses(self.second, r, refusal, what);
    }

    /// The layer less the book at the cut `k`, of a layer that paid what it paid.
    fn difference(&mut self, k: u64) -> i128 {
        difference(&mut self.fx, k, DEPOSITED - PAID)
    }
}

fn ask(fx: &mut Fx, who: Caller, r: MatchRequest, now: Time) -> Result<MatchReply, Refusal> {
    let ctx = at(fx.ctx(who), now);
    fx.ledger
        .match_correction(&ctx, r, b"ticket 50: paid after the release")
        .map(|a| a.value)
}

/// The layer holding `layer`, less the book's side, at the cut `k`.
fn difference(fx: &mut Fx, k: u64, layer: u64) -> i128 {
    let c = fx
        .ledger
        .record_positions(
            PositionCut {
                next_seq: k,
                height: 9,
                positions: vec![(usd(), Minor::new(layer))],
            },
            140,
        )
        .unwrap();
    c.rows[0].difference()
}

/// The running sum of the positions is what a scan of the book gives.
fn sum_is_the_scan(fx: &Fx) {
    let (through, held) = fx.ledger.state().settlement().tally();
    assert_eq!(*held, fx.ledger.state().tally_from_scratch(through));
}

/// Bring the running sum as far as the final positions, as ticks do.
fn sum_on(fx: &mut Fx) {
    while fx.ledger.tally_behind() {
        fx.ledger.tally_on_tick();
    }
}

fn paid_after_proof(fx: &Fx) -> usize {
    let incidents = fx.ledger.state().ops().incidents();
    incidents
        .filter(|i| i.kind == IncidentKind::PaidAfterProof)
        .count()
}

fn facts_of(a: &AuditRecord) -> CorrectionFacts {
    a.subject
        .iter()
        .find_map(|s| match s {
            AuditSubject::Correction(f) => Some(**f),
            _ => None,
        })
        .expect("the audit record says what was matched")
}

// ---------------------------------------------------------------- 1, 2: what a match changes

/// `AC-K1.7`, `AC-J3.3`: the first person's proposal changes nothing; once a second one agrees, the
/// comparison no longer differs by the amount, and no balance, posting or state has moved. Both
/// ways of correcting the payment.
#[test]
fn ac_k1_7_and_j3_3_a_match_takes_the_payment_off_the_comparison_and_moves_nothing() {
    use crate::leaves::kind;
    type Correct = fn(&mut Late) -> MatchRequest;
    for (how, correct) in [
        ("direct", Late::direct as Correct),
        ("via", Late::through as Correct),
    ] {
        let mut l = late();
        assert_eq!(l.difference(2), -i128::from(PAID), "{how}: before");
        let r = correct(&mut l);
        assert_eq!(l.difference(2), -i128::from(PAID), "{how}: corrected");
        assert_eq!(available(&l.fx, &l.acct), i128::from(DEPOSITED - PAID));

        let root = l.fx.ledger.book().root().unwrap();
        let before: BTreeSet<_> = l.fx.ledger.state().all_leaves().into_iter().collect();
        let (first, second) = (l.first, l.second);
        let proposed = l.ask(first, r, 120).unwrap();
        assert!(!proposed.matched);
        assert_eq!(l.difference(2), -i128::from(PAID), "{how}: proposed");
        let proposal = last_audit(&l.fx);
        let reply = l.ask(second, r, 130).unwrap();
        assert!(reply.matched);
        assert_eq!(reply.facts.asset, usd());
        assert_eq!(reply.facts.amount, Minor::new(PAID));
        assert_eq!(l.difference(2), 0, "{how}: matched");
        sum_is_the_scan(&l.fx);

        // Nothing moved: the kernel's book is the same, and so is every operation.
        assert_eq!(l.fx.ledger.book().root().unwrap(), root, "{how}");
        assert_eq!(state_of(&l.fx, &l.op), OpState::Released);
        assert_eq!(available(&l.fx, &l.acct), i128::from(DEPOSITED - PAID));
        assert_eq!(l.fx.ledger.check_holdings(), Ok(()));
        assert_eq!(l.fx.ledger.trial_balance(&usd()), Ok(0));
        let after: BTreeSet<_> = l.fx.ledger.state().all_leaves().into_iter().collect();
        let changed: BTreeSet<u8> = before.symmetric_difference(&after).map(|x| x.0).collect();
        assert!(!changed.contains(&kind::OPERATION), "{how}: {changed:?}");
        assert!(!changed.contains(&kind::RESERVATION), "{how}: {changed:?}");
        assert!(
            !changed.contains(&kind::OPERATOR_INCIDENT),
            "{how}: {changed:?}"
        );

        // The audit trail says who agreed to what, and points at the first one's justification.
        let a = last_audit(&l.fx);
        assert_eq!(a.class, AuditClass::OperatorIntervention);
        let who: Vec<_> = a.authorities.iter().map(|u| u.principal).collect();
        assert_eq!(who, [second.principal, first.principal]);
        assert!(a.justification.is_some() && proposal.justification.is_some());
        assert_eq!(facts_of(&a), reply.facts);
        assert_eq!(reply.facts.agrees_to, Some(proposal.operation_ref));
        assert_eq!(facts_of(&proposal), proposed.facts);
        assert_eq!(proposed.facts.agrees_to, None);
    }
}

/// `AC-J3.3`: a match hides its own payment only.
#[test]
fn ac_j3_3_another_difference_is_still_shown_after_a_match() {
    let mut l = late();
    let r = l.direct();
    l.matched(r);
    assert_eq!(l.difference(2), 0);
    assert_eq!(difference(&mut l.fx, 2, DEPOSITED - PAID - 1), -1);
    assert_eq!(difference(&mut l.fx, 2, DEPOSITED), i128::from(PAID));
}

// ---------------------------------------------------------------- 3, 4: the conditions

/// Condition 2: a person, with this command's own authority.
#[test]
fn req_rc_8_only_a_person_with_its_own_authority_matches() {
    let mut l = late();
    let r = l.direct();
    let kind = [OperatorOpKind::MatchCorrection];
    // An organisation and an agent that hold the authority.
    let organisation = l.fx.operator();
    grant_kinds(&mut l.fx, organisation.principal, &kind);
    l.refuses(organisation, r, Refusal::NotAuthorised, "organisation");
    let first = l.first;
    let agent = l.fx.agent(first.principal);
    grant_kinds(&mut l.fx, agent.principal, &kind);
    l.refuses(agent, r, Refusal::NotAuthorised, "agent");
    // The right to resolve operations is not this one, nor is any other kind.
    let others: Vec<OperatorOpKind> = OperatorOpKind::ALL
        .into_iter()
        .filter(|k| {
            // Every kind but this one, a catch-all's last, and the one that is granted alone.
            !matches!(
                k,
                OperatorOpKind::MatchCorrection
                    | OperatorOpKind::Resume
                    | OperatorOpKind::OpenIdentity
            )
        })
        .collect();
    let other = staff(&mut l.fx, &others);
    l.refuses(other, r, Refusal::NotAuthorised, "another kind");
    let left = staff(&mut l.fx, &kind);
    revoke_all(&mut l.fx, left);
    l.refuses(left, r, Refusal::AuthorityRevoked, "revoked");
    // And a justification.
    let ctx = at(l.fx.ctx(first), 125);
    let bare = l.fx.ledger.match_correction(&ctx, r, b"");
    assert_eq!(bare.map(|a| a.value), Err(Refusal::JustificationRequired));
}

/// Conditions 3 to 6: the operation, that it is matched once, and its record.
#[test]
fn req_rc_8_the_operation_was_released_and_its_record_is_the_payment() {
    let mut l = late();
    let r = l.direct();
    let unknown = l.fx.op();
    l.refused(
        MatchRequest { op: unknown, ..r },
        Refusal::UnknownOperation,
        "no such operation",
    );
    // Not an outbound leg, and one that was not released.
    let (via, ..) = moved(&mut l.fx, l.owner, l.acct, (5, 5), 111);
    l.refused(
        MatchRequest { op: via, ..r },
        Refusal::InvalidTransition,
        "a reservation",
    );
    let open = withdrawn_in_review(&mut l.fx, l.owner, l.acct, 5);
    l.refused(
        MatchRequest { op: open, ..r },
        Refusal::InvalidTransition,
        "in review",
    );
    // The record: none, of another kind, of another operation, of another instance.
    for (what, record) in [
        ("no record", coordinate(7)),
        ("a deposit", coordinate(0)),
        (
            "another instance",
            crate::settlement::Coordinate {
                instance: 2,
                ..coordinate(1)
            },
        ),
    ] {
        l.refused(
            MatchRequest { record, ..r },
            Refusal::EvidenceInsufficient,
            what,
        );
    }
    // One that is not final yet.
    let early = record(2, EventKind::Withdrawn, Some(l.op), None, PAID);
    l.fx.ledger.record_observation(early, 112).unwrap();
    l.refused(
        MatchRequest {
            record: coordinate(2),
            ..r
        },
        Refusal::EvidenceInsufficient,
        "not final",
    );
    l.matched(r);
    l.refused(r, Refusal::InvalidTransition, "matched already");
}

/// Condition 6: a payment of another amount than the withdrawal's is matched with nothing.
#[test]
fn req_rc_8_a_payment_of_another_amount_is_never_matched() {
    let (mut fx, owner, acct) = deposited(CORRECTION_MATCHES);
    let op = withdrawn_in_review(&mut fx, owner, acct, PAID);
    release_without_proof(&mut fx, op);
    paid(&mut fx, 1, op, PAID - 1);
    let (first, second) = matchers(&mut fx);
    let mut l = Late {
        fx,
        owner,
        acct,
        op,
        first,
        second,
    };
    for amount in [PAID, PAID - 1] {
        let correction = redeem(&mut l.fx, owner, acct, amount, 110);
        let r = l.request(correction, None);
        l.refused(r, Refusal::EvidenceInsufficient, "another amount");
    }
}

/// Conditions 7 to 9: what corrects it is a redemption of that amount, made after the release, from
/// the account the release credited.
#[test]
fn req_rc_8_the_correction_takes_the_amount_from_the_account_that_got_it_back() {
    // Made before the release, from the same account.
    let (mut fx, owner, acct) = deposited(CORRECTION_MATCHES);
    let op = withdrawn_in_review(&mut fx, owner, acct, PAID);
    let early = redeem(&mut fx, owner, acct, PAID, 50);
    release_without_proof(&mut fx, op);
    paid(&mut fx, 1, op, PAID);
    let (first, second) = matchers(&mut fx);
    let mut l = Late {
        fx,
        owner,
        acct,
        op,
        first,
        second,
    };
    let no = Refusal::EvidenceInsufficient;
    let r = l.request(early, None);
    l.refused(r, no, "before the release");
    let unknown = l.fx.op();
    let r = l.request(unknown, None);
    l.refused(r, Refusal::UnknownOperation, "no such redemption");
    // Not a redemption: the withdrawal itself, and an issue.
    let r = l.request(op, None);
    l.refused(r, no, "the withdrawal itself");
    let ctx = at(l.fx.ctx(l.fx.operator()), 101);
    l.fx.ledger
        .issue(&ctx, usd(), acct, Minor::new(PAID))
        .unwrap();
    let r = l.request(ctx.op, None);
    l.refused(r, no, "an issue");
    let less = redeem(&mut l.fx, owner, acct, PAID - 1, 110);
    let r = l.request(less, None);
    l.refused(r, no, "another amount");
    // From another account, that never got the amount.
    let (other_owner, other) = funded_in(&mut l.fx, PAID, Custody::Delegated);
    let elsewhere = redeem(&mut l.fx, other_owner, other, PAID, 110);
    let r = l.request(elsewhere, None);
    l.refused(r, no, "from another account");
    // And one that is all of it.
    let r = l.direct();
    l.matched(r);
}

/// Condition 9, through a reservation: on that account, after the release, captured whole into the
/// account it was redeemed from, before the redemption.
#[test]
fn req_rc_8_a_reservation_carries_the_whole_amount_or_none() {
    let no = Refusal::EvidenceInsufficient;
    let mut l = late();
    // A partial capture, and the same amount in the receiving account.
    let (part, to_owner, to) = moved(&mut l.fx, l.owner, l.acct, (PAID, PAID - 1), 104);
    let ctx = at(l.fx.ctx(l.fx.operator()), 106);
    l.fx.ledger.issue(&ctx, usd(), to, Minor::new(1)).unwrap();
    let from_to = redeem(&mut l.fx, to_owner, to, PAID, 110);
    let r = l.request(from_to, Some(part));
    l.refused(r, no, "a partial capture");
    // Without naming the reservation, and naming one that is something else.
    let r = l.request(from_to, None);
    l.refused(r, no, "not from the account credited");
    for (what, via) in [("the withdrawal", l.op), ("the redemption", from_to)] {
        let r = l.request(from_to, Some(via));
        l.refused(r, no, what);
    }
    // Another account's reservation, and one captured into another account.
    let (other_owner, other) = funded_in(&mut l.fx, PAID, Custody::Delegated);
    let (foreign, shop_owner, shop) = moved(&mut l.fx, other_owner, other, (PAID, PAID), 111);
    let from_shop = redeem(&mut l.fx, shop_owner, shop, PAID, 115);
    let r = l.request(from_shop, Some(foreign));
    l.refused(r, no, "another payer");
    let (via, to_owner, to) = moved(&mut l.fx, l.owner, l.acct, (PAID, PAID), 116);
    let r = l.request(from_shop, Some(via));
    l.refused(r, no, "another destination");
    // Redeemed directly: a reservation has nothing to do with it.
    let ctx = at(l.fx.ctx(l.fx.operator()), 117);
    l.fx.ledger
        .issue(&ctx, usd(), l.acct, Minor::new(PAID))
        .unwrap();
    let direct = redeem(&mut l.fx, l.owner, l.acct, PAID, 118);
    let r = l.request(direct, Some(via));
    l.refused(r, no, "a reservation it did not go through");
    // Redeemed from the receiving account before the capture.
    let ctx = at(l.fx.ctx(l.fx.operator()), 118);
    l.fx.ledger
        .issue(&ctx, usd(), to, Minor::new(PAID))
        .unwrap();
    let after = redeem(&mut l.fx, to_owner, to, PAID, 119);
    l.matched(l.request(after, Some(via)));
}

/// Condition 9: a capture made after the redemption did not feed it, and a reservation made before
/// the release did not hold what it gave back.
#[test]
fn req_rc_8_the_order_is_release_reserve_capture_redeem() {
    let no = Refusal::EvidenceInsufficient;
    let (mut fx, owner, acct) = deposited(CORRECTION_MATCHES);
    let op = withdrawn_in_review(&mut fx, owner, acct, PAID);
    // Reserved before the release, captured after it.
    let to_owner = fx.person();
    let to = fx.account(&to_owner, Custody::Delegated);
    let early = at(fx.ctx(owner), 50);
    fx.ledger
        .reserve(&early, acct, usd(), Minor::new(PAID))
        .unwrap();
    release_without_proof(&mut fx, op);
    paid(&mut fx, 1, op, PAID);
    fx.ledger
        .capture(&at(early, 101), to, Minor::new(PAID))
        .unwrap();
    let (first, second) = matchers(&mut fx);
    let mut l = Late {
        fx,
        owner,
        acct,
        op,
        first,
        second,
    };
    let correction = redeem(&mut l.fx, to_owner, to, PAID, 110);
    let r = l.request(correction, Some(early.op));
    l.refused(r, no, "reserved before the release");
    // Captured into the same account after that redemption.
    let ctx = at(l.fx.ctx(owner), 111);
    l.fx.ledger
        .reserve(&ctx, acct, usd(), Minor::new(PAID))
        .unwrap();
    let r = l.request(correction, Some(ctx.op));
    l.refused(r, no, "not captured yet");
    l.fx.ledger
        .capture(&at(ctx, 112), to, Minor::new(PAID))
        .unwrap();
    l.refused(r, no, "captured after the redemption");
}

// ---------------------------------------------------------------- 5: each record once

/// Condition 11: two late payments of the same amount need a redemption each, and a reservation
/// each.
#[test]
fn req_rc_8_a_redemption_and_a_reservation_serve_one_match() {
    let mut l = late();
    // The second one was withdrawn and paid too, from the same account.
    let other = withdrawn_in_review(&mut l.fx, l.owner, l.acct, PAID);
    release_without_proof(&mut l.fx, other);
    paid(&mut l.fx, 2, other, PAID);
    assert_eq!(difference(&mut l.fx, 3, DEPOSITED - 2 * PAID), -60);
    // Two redemptions from the receiving account, of one reservation's amount.
    let (via, to_owner, to) = moved(&mut l.fx, l.owner, l.acct, (PAID, PAID), 104);
    let one = redeem(&mut l.fx, to_owner, to, PAID, 110);
    let ctx = at(l.fx.ctx(l.fx.operator()), 111);
    l.fx.ledger
        .issue(&ctx, usd(), to, Minor::new(PAID))
        .unwrap();
    let two = redeem(&mut l.fx, to_owner, to, PAID, 112);
    l.matched(l.request(one, Some(via)));
    let second = MatchRequest {
        op: other,
        record: coordinate(2),
        correction: one,
        via: Some(via),
    };
    l.refused(second, Refusal::InvalidTransition, "the same redemption");
    let same_via = MatchRequest {
        correction: two,
        ..second
    };
    l.refused(same_via, Refusal::InvalidTransition, "the same reservation");
    assert_eq!(difference(&mut l.fx, 3, DEPOSITED - 2 * PAID), -30);
    // Its own correction matches it.
    let own = redeem(&mut l.fx, l.owner, l.acct, PAID, 113);
    l.matched(MatchRequest {
        correction: own,
        via: None,
        ..second
    });
    assert_eq!(difference(&mut l.fx, 3, DEPOSITED - 2 * PAID), 0);
}

/// Two final payments of one operation: the comparison counts the operation once, so a match takes
/// one amount away, and the second payment goes on showing.
#[test]
fn req_rc_8_a_second_payment_of_the_same_operation_goes_on_showing() {
    let mut l = late();
    paid(&mut l.fx, 2, l.op, PAID);
    let layer = DEPOSITED - 2 * PAID;
    assert_eq!(difference(&mut l.fx, 3, layer), -60);
    let r = l.direct();
    l.matched(r);
    assert_eq!(difference(&mut l.fx, 3, layer), -30);
    let correction = redeem(&mut l.fx, l.owner, l.acct, PAID, 114);
    let again = MatchRequest {
        record: coordinate(2),
        ..l.request(correction, None)
    };
    l.refused(again, Refusal::InvalidTransition, "a second match");
    sum_is_the_scan(&l.fx);
}

// ---------------------------------------------------------------- 6: two persons

#[test]
fn err_approval_required_the_same_person_twice_is_not_two() {
    let mut l = late();
    let r = l.direct();
    let first = l.first;
    l.ask(first, r, 120).unwrap();
    l.refuses(first, r, Refusal::ApprovalRequired, "the same person");
    // By another grant either: it is the person that counts.
    grant_kinds(
        &mut l.fx,
        first.principal,
        &[OperatorOpKind::MatchCorrection],
    );
    l.refuses(first, r, Refusal::ApprovalRequired, "by another grant");
    assert_eq!(l.difference(2), -30);
}

/// Any other combination of the four, from either person, takes the proposal's place.
#[test]
fn req_rc_8_another_combination_replaces_the_proposal() {
    let mut l = late();
    let right = l.direct();
    let ctx = at(l.fx.ctx(l.fx.operator()), 111);
    l.fx.ledger
        .issue(&ctx, usd(), l.acct, Minor::new(PAID))
        .unwrap();
    let another = redeem(&mut l.fx, l.owner, l.acct, PAID, 112);
    let wrong = l.request(another, None);
    let (first, second) = (l.first, l.second);
    assert!(!l.ask(first, wrong, 120).unwrap().matched);
    // The second one names the right redemption: that is not an agreement.
    assert!(!l.ask(second, right, 121).unwrap().matched);
    // The first one agrees to it; it made another proposal, now gone.
    assert!(l.ask(first, right, 122).unwrap().matched);
    assert_eq!(l.fx.ledger.state().ops().corrects(&another), None);
    // The same person corrects its own proposal, too.
    let mut l = late();
    let r = l.direct();
    let ctx = at(l.fx.ctx(l.fx.operator()), 111);
    l.fx.ledger
        .issue(&ctx, usd(), l.acct, Minor::new(PAID))
        .unwrap();
    let another = redeem(&mut l.fx, l.owner, l.acct, PAID, 112);
    let wrong = l.request(another, None);
    let (first, second) = (l.first, l.second);
    assert!(!l.ask(first, wrong, 120).unwrap().matched);
    assert!(!l.ask(first, r, 121).unwrap().matched);
    assert!(l.ask(second, r, 122).unwrap().matched);
}

/// `REQ-OS-3`: each of the two holds its own authority, and the first one's is read again. However
/// it was lost, its proposal is void and the second command stands as a new one.
#[test]
fn req_rc_8_a_proposal_does_not_outlive_the_right_it_was_made_under() {
    for (how, lapses, lose) in WAYS_TO_LOSE_A_RIGHT {
        let mut l = late();
        let r = l.direct();
        let first = holder(&mut l.fx, OperatorOpKind::MatchCorrection, lapses);
        let (second, third) = (l.first, l.second);
        assert!(!l.ask(first, r, 84).unwrap().matched, "{how}");
        lose(&mut l.fx, first);
        assert!(!l.ask(second, r, 120).unwrap().matched, "{how}");
        assert_eq!(l.difference(2), -30, "{how}");
        assert_eq!(l.ask(second, r, 121), Err(Refusal::ApprovalRequired));
        assert!(l.ask(third, r, 122).unwrap().matched, "{how}");
        assert_eq!(l.difference(2), 0, "{how}");
    }
}

/// The redemption was matched elsewhere between the two commands: the agreement is refused.
#[test]
fn req_rc_8_a_redemption_matched_meanwhile_refuses_the_agreement() {
    let mut l = late();
    let other = withdrawn_in_review(&mut l.fx, l.owner, l.acct, PAID);
    release_without_proof(&mut l.fx, other);
    paid(&mut l.fx, 2, other, PAID);
    let r = l.direct();
    let (first, second) = (l.first, l.second);
    l.ask(first, r, 120).unwrap();
    l.matched(MatchRequest {
        op: other,
        record: coordinate(2),
        ..r
    });
    l.refuses(second, r, Refusal::InvalidTransition, "matched elsewhere");
}

// ---------------------------------------------------------------- 7: the running sum

/// The running sum takes the correction wherever it stands when the match is made, behind the
/// payment's record, at it or past it, and a cut before the payment is what it always was.
#[test]
fn req_pr_5_a_match_reaches_the_sum_behind_at_and_past_the_record() {
    for through in 1..=3 {
        let (mut fx, owner, acct) = deposited(CORRECTION_MATCHES);
        let op = withdrawn_in_review(&mut fx, owner, acct, PAID);
        release_without_proof(&mut fx, op);
        let (first, second) = matchers(&mut fx);
        let correction = redeem(&mut fx, owner, acct, PAID, 98);
        // Another deposit at position 1, and the payment at position 2.
        let deposit = record(1, EventKind::Deposited, None, Some(acct), 7);
        fx.ledger.record_observation(deposit, 99).unwrap();
        check(&mut fx, 1, true);
        paid(&mut fx, 2, op, PAID);
        // A comparison at a cut brings the sum as far as the cut.
        if through > 1 {
            difference(&mut fx, through, DEPOSITED);
        }
        assert_eq!(fx.ledger.state().settlement().tally().0, through);
        let r = MatchRequest {
            op,
            record: coordinate(2),
            correction,
            via: None,
        };
        assert!(!ask(&mut fx, first, r, 120).unwrap().matched);
        assert!(ask(&mut fx, second, r, 130).unwrap().matched);
        sum_is_the_scan(&fx);
        sum_on(&mut fx);
        assert_eq!(
            fx.ledger.state().settlement().tally().0,
            3,
            "from {through}"
        );
        sum_is_the_scan(&fx);
        for (cut, layer) in [
            (3, DEPOSITED + 7 - PAID),
            (2, DEPOSITED + 7),
            (1, DEPOSITED),
        ] {
            assert_eq!(difference(&mut fx, cut, layer), 0, "from {through}, {cut}");
        }
    }
}

// ---------------------------------------------------------------- 8: a repeat

/// `REQ-OP-10`: the same client key answers what it answered, for the proposal once it was agreed
/// to, and for the agreement; and another request under it is a conflict.
#[test]
fn req_op_10_a_repeat_returns_the_first_answer() {
    let mut l = late();
    let r = l.through();
    let first = at(l.fx.ctx(l.first), 120);
    let second = at(l.fx.ctx(l.second), 130);
    let why = b"ticket 50";
    let send = |l: &mut Late, ctx: &Ctx, r| l.fx.ledger.match_correction(ctx, r, why);
    let proposed = send(&mut l, &first, r).unwrap();
    let again = send(&mut l, &first, r).unwrap();
    assert_eq!(again.value, proposed.value);
    let agreed = send(&mut l, &second, r).unwrap();
    let before = l.fx.ledger.state().all_leaves();
    for (ctx, answer) in [(&first, &proposed), (&second, &agreed)] {
        let again = send(&mut l, &at(*ctx, 500), r).unwrap();
        assert_eq!(again.value, answer.value);
        assert_eq!(again.record, answer.record);
    }
    assert!(l.fx.ledger.state().all_leaves() == before);
    let other = MatchRequest { via: None, ..r };
    assert_eq!(
        send(&mut l, &first, other).map(|a| a.value),
        Err(Refusal::ClientKeyReused)
    );
}

// ---------------------------------------------------------------- 9: the rules version

/// Before its rules version the command and a grant of its kind are malformed, and recorded
/// nowhere. A payment that came before the upgrade is matched after it.
#[test]
fn req_rt_20_before_its_rules_version_there_is_no_such_command() {
    for generation in 0..CORRECTION_MATCHES {
        let mut l = late_at(generation);
        let r = l.direct();
        l.fx.ledger.set_generation(generation, false);
        let before = l.fx.ledger.state().all_leaves();
        let trail = l.fx.ledger.state().audit().outbox().count();
        l.fx.ledger.record_calls(true);
        let first = l.first;
        assert_eq!(l.ask(first, r, 120), Err(Refusal::MalformedCommand));
        let ctx = l.fx.ctx(l.fx.operator());
        let kinds = NonEmptySet::one(OperatorOpKind::MatchCorrection);
        let granted =
            l.fx.ledger
                .grant_operator(&ctx, first.principal, kinds, None, b"staff");
        assert_eq!(granted.map(|a| a.value), Err(Refusal::MalformedCommand));
        assert!(l.fx.ledger.take_calls().is_empty(), "{generation}");
        assert!(l.fx.ledger.state().all_leaves() == before, "{generation}");
        assert_eq!(l.fx.ledger.state().audit().outbox().count(), trail);
        l.fx.ledger.set_generation(CORRECTION_MATCHES, false);
        l.matched(r);
        assert_eq!(l.difference(2), 0);
    }
}

/// The kind joins no catch-all: a grant that lists every older kind is one or is not, as before.
#[test]
fn req_os_1_the_new_kind_changes_no_older_catch_all() {
    let all: BTreeSet<OperatorOpKind> = OperatorOpKind::ALL.into();
    let mut older = all.clone();
    older.remove(&OperatorOpKind::MatchCorrection);
    older.remove(&OperatorOpKind::RemoveAsset);
    assert!(OperatorOpKind::is_catch_all(
        &NonEmptySet::new(older.clone()).unwrap()
    ));
    assert!(OperatorOpKind::is_catch_all(
        &NonEmptySet::new(all).unwrap()
    ));
    older.remove(&OperatorOpKind::Resume);
    older.insert(OperatorOpKind::MatchCorrection);
    assert!(!OperatorOpKind::is_catch_all(
        &NonEmptySet::new(older).unwrap()
    ));
}

// ---------------------------------------------------------------- 10: export and import

/// The same leaves, but for the index of records by position: an import builds it again, and a book
/// at the chained rules version keeps none (`T-043-06`).
fn same_leaves(back: &State, s: &State) {
    let of = |x: &State| -> Vec<(u8, Vec<u8>, Vec<u8>)> {
        let mut leaves = x.all_leaves();
        leaves.retain(|l| l.0 != crate::leaves::kind::INGESTED_AT);
        leaves
    };
    assert!(of(back) == of(s));
}

fn rebuilt(s: &State, sections: &[crate::export::Section]) -> Option<State> {
    State::from_sections(sections, &s.chain_head()).ok()
}

/// A match and an open proposal cross an export; both books then answer alike. A book with neither
/// writes neither section.
#[test]
fn req_rc_3_matches_and_proposals_cross_an_export() {
    let mut l = late();
    let names = |s: &State| -> Vec<String> {
        let all = s.sections();
        let new = all.iter().map(|x| x.name().to_string());
        new.filter(|n| n == "service.corrections" || n == "service.open-reversals")
            .collect()
    };
    let r = l.through();
    assert_eq!(names(l.fx.ledger.state()), Vec::<String>::new());
    let first = l.first;
    l.ask(first, r, 120).unwrap();
    for matched in [false, true] {
        if matched {
            let second = l.second;
            l.ask(second, r, 130).unwrap();
        }
        sum_on(&mut l.fx);
        let s = l.fx.ledger.state();
        assert_eq!(names(s), ["service.corrections"]);
        let back = rebuilt(s, &s.sections()).expect("the export reads back");
        same_leaves(&back, s);
        assert_eq!(back.ops().correction(&l.op), s.ops().correction(&l.op));
        let whole = State::from_whole_leaves(s.all_leaves(), &s.chain_head()).unwrap();
        assert!(whole.all_leaves() == s.all_leaves(), "matched {matched}");
    }
}

/// An import refuses a match the book does not bear out, whatever its digests say.
#[test]
fn req_rc_3_an_import_refuses_a_forged_match() {
    use crate::export::Section;
    let mut l = late();
    let r = l.through();
    let unrelated = {
        let ctx = at(l.fx.ctx(l.fx.operator()), 111);
        let (owner, acct) = funded_in(&mut l.fx, PAID, Custody::Delegated);
        let _ = ctx;
        redeem(&mut l.fx, owner, acct, PAID, 112)
    };
    l.matched(r);
    let s = l.fx.ledger.state();
    let Some(Correction::Matched(real)) = s.ops().correction(&l.op).copied() else {
        panic!("matched");
    };
    let with = |m: Correction| {
        let mut sections = s.sections();
        let last = sections.last_mut().unwrap();
        assert_eq!(last.name(), "service.corrections");
        let mut forged = Section::new("service.corrections");
        forged.push(&m);
        *last = forged;
        rebuilt(s, &sections)
    };
    assert!(with(Correction::Matched(real)).is_some());
    let forge = |f: fn(&mut crate::operator::CorrectionMatch, OperationId)| {
        let mut m = real;
        f(&mut m, unrelated);
        Correction::Matched(m)
    };
    for (what, forged) in [
        (
            "another redemption",
            forge(|m, x| m.proposed.request.correction = x),
        ),
        (
            "no reservation",
            forge(|m, _| m.proposed.request.via = None),
        ),
        (
            "another record",
            forge(|m, _| m.proposed.request.record = coordinate(0)),
        ),
        ("another operation", forge(|m, x| m.proposed.request.op = x)),
        ("one person twice", forge(|m, _| m.by = m.proposed.by)),
    ] {
        assert!(with(forged).is_none(), "{what}");
    }
}

// ---------------------------------------------------------------- 11: a capture and its reversal

fn reversers(fx: &mut Fx) -> (Caller, Caller) {
    (
        staff(fx, &[OperatorOpKind::ProposeReversal]),
        staff(fx, &[OperatorOpKind::ApproveReversal]),
    )
}

fn propose(fx: &mut Fx, who: Caller, op: OperationId, now: Time) -> Result<OperationId, Refusal> {
    let ctx = at(fx.ctx(who), now);
    let r = fx.ledger.propose_reversal(&ctx, op, b"chargeback 51");
    r.map(|a| a.value)
}

fn approve(fx: &mut Fx, who: Caller, proposal: OperationId, now: Time) -> Result<(), Refusal> {
    let ctx = at(fx.ctx(who), now);
    let r = fx.ledger.approve_reversal(&ctx, proposal, b"confirmed");
    r.map(|_| ())
}

/// The receiving account gets the amount again, so that a reversal of its capture has what to
/// return.
fn refill(l: &mut Late, r: &MatchRequest, now: Time) -> AccountId {
    let status = l.fx.ledger.state().reservations().status(&r.via.unwrap());
    let Some(crate::reservation::Status::Closed(
        _,
        crate::reservation::Closing::Captured { destination, .. },
    )) = status
    else {
        panic!("captured");
    };
    let ctx = at(l.fx.ctx(l.fx.operator()), now);
    l.fx.ledger
        .issue(&ctx, usd(), destination, Minor::new(PAID))
        .unwrap();
    destination
}

/// Condition 10: while a reversal of the capture is open, nothing is matched; once it is approved,
/// nothing ever is.
#[test]
fn req_rc_8_no_match_rests_on_a_capture_being_reversed() {
    let mut l = late();
    let r = l.through();
    let to = refill(&mut l, &r, 111);
    let (proposer, approver) = reversers(&mut l.fx);
    let reversal = propose(&mut l.fx, proposer, r.via.unwrap(), 112).unwrap();
    l.refused(r, Refusal::InvalidTransition, "a reversal is open");
    approve(&mut l.fx, approver, reversal, 113).unwrap();
    assert_eq!(available(&l.fx, &to), 0);
    assert_eq!(available(&l.fx, &l.acct), i128::from(DEPOSITED));
    l.refused(r, Refusal::InvalidTransition, "the capture was reversed");
    assert_eq!(l.difference(2), -30);
}

/// The match proposed, then the reversal proposed and approved: the agreement is refused.
#[test]
fn req_rc_8_a_reversal_between_the_two_refuses_the_agreement() {
    let mut l = late();
    let r = l.through();
    refill(&mut l, &r, 111);
    let (proposer, approver) = reversers(&mut l.fx);
    let (first, second) = (l.first, l.second);
    l.ask(first, r, 112).unwrap();
    let reversal = propose(&mut l.fx, proposer, r.via.unwrap(), 113).unwrap();
    l.refuses(second, r, Refusal::InvalidTransition, "open");
    approve(&mut l.fx, approver, reversal, 114).unwrap();
    l.refuses(second, r, Refusal::InvalidTransition, "approved");
    assert_eq!(l.difference(2), -30);
    assert_eq!(l.fx.ledger.check_holdings(), Ok(()));
}

/// A reversal that ended without an approval holds nothing: the match is agreed. Several open at
/// once hold it until the last one ends.
#[test]
fn req_rc_8_a_reversal_that_ended_without_approval_holds_nothing() {
    let mut l = late();
    let r = l.through();
    let (proposer, _) = reversers(&mut l.fx);
    let (first, second) = (l.first, l.second);
    l.ask(first, r, 112).unwrap();
    let one = propose(&mut l.fx, proposer, r.via.unwrap(), 113).unwrap();
    let two = propose(&mut l.fx, proposer, r.via.unwrap(), 114).unwrap();
    let via = r.via.unwrap();
    let open = |l: &Late| l.fx.ledger.state().ops().open_reversals(&via).count();
    assert_eq!(open(&l), 2);
    let resolver = staff(&mut l.fx, &[OperatorOpKind::ResolveOperation]);
    for (reversal, left) in [(one, true), (two, false)] {
        end(&mut l.fx, resolver, reversal);
        if left {
            l.refuses(second, r, Refusal::InvalidTransition, "one is still open");
        }
    }
    let reply = l.ask(second, r, 130).unwrap();
    assert!(reply.matched);
    assert_eq!(l.difference(2), 0);
}

/// A proposed reversal ends without approval: past its deadline, and released by an operator, with
/// no evidence to cite, since it has no external leg.
fn end(fx: &mut Fx, resolver: Caller, reversal: OperationId) {
    let late = 1_000_000;
    fx.ledger.tick(late).unwrap();
    assert_eq!(state_of(fx, &reversal), OpState::NeedsReview);
    let release = Resolve {
        op: reversal,
        target: Resolution::Release,
        evidence: ResolutionEvidence::NonInclusion,
    };
    let ctx = at(fx.ctx(resolver), late + 1);
    let released = fx
        .ledger
        .resolve_operation(&ctx, release, b"ticket 51: not approved")
        .map(|a| a.value);
    assert_eq!(released, Ok(OpState::Released));
}

/// `AC-K1.8`, `REQ-RC-2`: once the capture is in a match, its reversal is refused at the proposal.
#[test]
fn ac_k1_8_a_matched_capture_is_never_reversed() {
    let mut l = late();
    let r = l.through();
    let to = refill(&mut l, &r, 111);
    let (proposer, _) = reversers(&mut l.fx);
    l.matched(r);
    let before = l.fx.ledger.state().all_leaves();
    assert_eq!(
        propose(&mut l.fx, proposer, r.via.unwrap(), 140),
        Err(Refusal::InvalidTransition)
    );
    assert!(l.fx.ledger.state().all_leaves() == before);
    assert_eq!(available(&l.fx, &to), i128::from(PAID));
    assert_eq!(l.difference(2), 0);
}

/// `AC-K1.8`: a reversal proposed before the rules version is on no list, so the match is made, and
/// the reversal's approval is what is refused.
#[test]
fn ac_k1_8_a_reversal_from_before_the_upgrade_is_refused_at_its_approval() {
    let mut l = late();
    let r = l.through();
    let to = refill(&mut l, &r, 111);
    let (proposer, approver) = reversers(&mut l.fx);
    let via = r.via.unwrap();
    l.fx.ledger.set_generation(CORRECTION_MATCHES - 1, false);
    let before = l.fx.ledger.state().ops().all_open_reversals().count();
    let reversal = propose(&mut l.fx, proposer, via, 112).unwrap();
    assert_eq!(before, 0);
    assert_eq!(l.fx.ledger.state().ops().all_open_reversals().count(), 0);
    l.fx.ledger.set_generation(CORRECTION_MATCHES, false);
    l.matched(r);
    assert_eq!(
        approve(&mut l.fx, approver, reversal, 140),
        Err(Refusal::InvalidTransition)
    );
    assert_eq!(available(&l.fx, &to), i128::from(PAID));
    assert_eq!(available(&l.fx, &l.acct), i128::from(DEPOSITED - PAID));
    assert_eq!(l.difference(2), 0);
}

/// An open reversal crosses an export where the match looks for it.
#[test]
fn req_rc_3_an_open_reversal_crosses_an_export() {
    let mut l = late();
    let r = l.through();
    let (proposer, _) = reversers(&mut l.fx);
    let via = r.via.unwrap();
    let reversal = propose(&mut l.fx, proposer, via, 112).unwrap();
    sum_on(&mut l.fx);
    let s = l.fx.ledger.state();
    let sections = s.sections();
    assert_eq!(sections.last().unwrap().name(), "service.open-reversals");
    let back = rebuilt(s, &sections).expect("the export reads back");
    same_leaves(&back, s);
    assert_eq!(back.ops().open_reversals(&via).next(), Some(&reversal));
}

// ---------------------------------------------------------------- 12: a reset of the chain

/// Amendment 0041: a new sequence of the layer's chain takes no earlier record away. The payment
/// from before it is matched as any other.
#[test]
fn req_sa_10_a_payment_from_before_a_reset_is_matched() {
    use crate::settlement::{EpochOutcome, SettlementEpoch};
    const BOOK: [u8; 32] = [0xB0; 32];
    let mut l = late();
    super::epochs::name_the_book(&mut l.fx, BOOK);
    let r = l.direct();
    let next = SettlementEpoch {
        epoch: 2,
        base: 2,
        from_seq: 2,
        at: 195,
        book: BOOK,
        previous: None,
    };
    assert!(matches!(
        l.fx.ledger.start_epoch(ADAPTER, next, 115),
        Ok(EpochOutcome::Started(_))
    ));
    assert_eq!(l.difference(2), -30);
    l.matched(r);
    assert_eq!(l.difference(2), 0);
}

// ---------------------------------------------------------------- 13: how it was released

/// A withdrawal released on a proof that it could not take effect, and then paid: the match is made,
/// the reply and the audit record say so, and an incident is raised, at the agreement only.
#[test]
fn req_rc_8_a_payment_after_a_proof_is_an_incident() {
    let (mut fx, owner, acct) = deposited(CORRECTION_MATCHES);
    let op = withdrawn_in_review(&mut fx, owner, acct, PAID);
    let head = FinalisedHead {
        height: 5 + WINDOW + 1,
        next_seq: 1,
    };
    let unmoved = KeyNonce {
        key: signing_key(&op),
        nonce: 0,
    };
    fx.ledger
        .observe_head(ADAPTER, head, &[unmoved], 60)
        .unwrap();
    assert_eq!(state_of(&fx, &op), OpState::Released);
    paid(&mut fx, 1, op, PAID);
    let (first, second) = matchers(&mut fx);
    let mut l = Late {
        fx,
        owner,
        acct,
        op,
        first,
        second,
    };
    let r = l.direct();
    let proposed = l.ask(first, r, 120).unwrap();
    assert!(!proposed.facts.released_without_proof);
    assert_eq!(paid_after_proof(&l.fx), 0);
    let agreed = l.ask(second, r, 130).unwrap();
    assert!(agreed.matched && !agreed.facts.released_without_proof);
    assert!(!facts_of(&last_audit(&l.fx)).released_without_proof);
    assert_eq!(paid_after_proof(&l.fx), 1);
    assert_eq!(l.difference(2), 0);
    // Without proof: said, and no incident.
    let mut l = late();
    let r = l.direct();
    assert!(l.matched(r).facts.released_without_proof);
    assert!(facts_of(&last_audit(&l.fx)).released_without_proof);
    assert_eq!(paid_after_proof(&l.fx), 0);
}

// ---------------------------------------------------------------- 14: who made the correction

/// The audit record names who made the redemption and the capture, whether they are the two persons
/// or others.
#[test]
fn req_at_3_the_audit_record_says_who_made_the_correction() {
    // By others: the issuer, and the account's owner.
    let mut l = late();
    let r = l.through();
    let (issuer, owner) = (l.fx.operator().principal, l.owner.principal);
    l.matched(r);
    let f = facts_of(&last_audit(&l.fx));
    assert_eq!((f.redeemed_by, f.captured_by), (issuer, Some(owner)));
    assert_eq!(f.released_to, l.acct);
    assert_ne!(f.redeemed_from, l.acct);
    // By the two: the first redeemed, the second captured.
    let mut l = late();
    let (first, second) = (l.first, l.second);
    let to_owner = l.fx.person();
    let to = l.fx.account(&to_owner, Custody::Delegated);
    let hold = [OperationKind::Reserve, OperationKind::Capture];
    l.fx.delegate(&l.owner, second.principal, l.acct, &hold, PAID);
    let ctx = at(l.fx.ctx(second), 104);
    l.fx.ledger
        .reserve(&ctx, l.acct, usd(), Minor::new(PAID))
        .unwrap();
    l.fx.ledger
        .capture(&at(ctx, 105), to, Minor::new(PAID))
        .unwrap();
    let issuance = GrantRequest {
        kind: GrantKind::Issuance,
        principal: first.principal,
        subject: Subject::Asset(usd()),
        ops: NonEmptySet::one(OperationKind::Redeem),
        per_operation: None,
        per_window: Some(Window {
            length: NonZeroU64::new(1_000_000).unwrap(),
            limit: nz(PAID),
        }),
        assets: Some(NonEmptySet::one(usd())),
        counterparties: None,
        parent: None,
        expires: None,
    };
    let g = l.fx.ctx(l.fx.operator());
    l.fx.ledger.grant_authority(&g, issuance).unwrap();
    let redeem = [OperationKind::Redeem];
    l.fx.delegate(&to_owner, first.principal, to, &redeem, PAID);
    let red = at(l.fx.ctx(first), 110);
    l.fx.ledger
        .redeem(&red, usd(), to, Minor::new(PAID))
        .unwrap();
    let r = l.request(red.op, Some(ctx.op));
    l.matched(r);
    let f = facts_of(&last_audit(&l.fx));
    assert_eq!(f.redeemed_by, first.principal);
    assert_eq!(f.captured_by, Some(second.principal));
}
