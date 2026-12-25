// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! Unit tests of the settlement legs over the real kernel and the simulated settlement layer
//! (`F-010`). The acceptance, invariant and error cases run in the conformance suite
//! (`crates/conformance/src/cases/f010.rs`) on both stores; these cover what needs the engine's
//! insides or the paths the suite does not take: a direct kernel replay, the outbox after a
//! restart, the deadline check at submission, re-inclusion after a fork, re-scans and gaps, late
//! execution, `resume` from `Final`, and the pending amendment's final failure.

use super::*;
use crate::ledger::settlement::Withdrawal;
use crate::lifecycle::State as OpState;
use crate::lifecycle::Trigger;
use crate::lifecycle::keys::inbound_reference;
use crate::settlement::driver::Driver;
use crate::settlement::sim::{Read, Sim, SimConfig};
use crate::settlement::{
    CanonicalCheck, Coordinate, Destination, EventKind, FinalisedHead, HeadReport, Incident,
    KeyNonce, Movement, NonceFact, Observation, ObservedFinality, OutboundInstruction, Payload,
    SettlementConfig, Signing, SigningRecord, SourceId, SupportDeclaration,
};
use ledger_kernel::book::{EventClass, Step, Unit};
use ledger_kernel::posting::{EntryDraft, PostingDraft, PostingKind, PostingMeta};

const ADAPTER: SourceId = SourceId([0xAD; 16]);
const WATCHER: SourceId = SourceId([0xC0; 16]);
const TO: Destination = Destination::Account([0x70; 32]);
const WINDOW: u64 = 6;

std::thread_local! {
    /// The code generation [`Lx::new`] runs its ledger at (`T-043-07`): 0, as every test here was
    /// written, unless a test runs others at the chained generation.
    static GENERATION: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}

/// A customer account of a new person, holding nothing.
fn empty(fx: &mut Fx) -> AccountId {
    let p = fx.person();
    fx.account(&p, Custody::Owned)
}

struct Lx {
    fx: Fx,
    sim: Sim,
    driver: Driver,
    suspense: AccountId,
    now: Time,
}

impl Lx {
    fn new() -> Lx {
        let mut fx = Fx::new();
        fx.issuer();
        let op = fx.operator();
        let ctx = fx.ctx(op);
        let suspense = fx
            .ledger
            .open_account(
                &ctx,
                OpenAccount {
                    owner: op.principal,
                    kind: AccountKind::Suspense,
                    custody: Custody::Delegated,
                    treasury_limits: BTreeMap::new(),
                    acknowledged: None,
                },
            )
            .unwrap()
            .value;
        let ctx = fx.ctx(op);
        fx.ledger
            .configure_settlement(
                &ctx,
                SettlementConfig {
                    authoritative: ADAPTER,
                    instance: 1,
                    suspense: Some(suspense),
                    inbound_deadline: 400,
                    expiry_window: WINDOW,
                    block_time: 1,
                    finality_margin: 10,
                },
            )
            .unwrap();
        fx.ledger
            .declare_support(
                ADAPTER,
                SupportDeclaration {
                    legs: [
                        (OperationKind::Redeem, usd()),
                        (OperationKind::Issue, usd()),
                    ]
                    .into(),
                },
            )
            .unwrap();
        let mut sim = Sim::new(SimConfig::default(), 0xF010);
        sim.seed_position(usd(), 1_000_000);
        fx.ledger
            .set_generation(GENERATION.with(|g| g.get()), false);
        Lx {
            fx,
            sim,
            driver: Driver::new(ADAPTER, WATCHER, 1),
            suspense,
            now: 10,
        }
    }

    fn cycle(&mut self) {
        self.driver
            .cycle(&mut self.fx.ledger, &mut self.sim, self.now);
    }

    fn settle(&mut self) {
        self.sim.produce();
        let best = self.sim.best();
        self.sim.finalise_to(best);
        self.cycle();
    }

    fn withdraw(&mut self, who: Caller, payer: AccountId, amount: u64, deadline: Time) -> Ctx {
        let ctx = self.fx.ctx(who);
        self.fx
            .ledger
            .withdraw(
                &ctx,
                &Withdrawal {
                    payer,
                    asset: usd(),
                    amount: Minor::new(amount),
                    deadline: Some(deadline),
                },
            )
            .unwrap();
        ctx
    }

    fn state(&self, op: &OperationId) -> OpState {
        self.fx.ledger.operation(op).unwrap().state()
    }

    fn path(&self, op: &OperationId) -> Vec<OpState> {
        self.fx
            .ledger
            .operation(op)
            .unwrap()
            .transitions()
            .iter()
            .map(|t| t.to)
            .collect()
    }

    fn view(&self, a: &AccountId) -> (i128, i128) {
        let v = self.fx.ledger.balance_view(a, &usd()).unwrap();
        (v.available, v.reserved)
    }

    /// Every settlement incident recorded: in the book's incidents leaf (the generations before
    /// the chained one), then on the audit trail's outbox (from it on, `T-043-07`).
    fn incidents(&self) -> Vec<Incident> {
        let state = self.fx.ledger.state();
        let mut out = state.settlement().incidents().to_vec();
        out.extend(state.audit().outbox().filter_map(|r| match r.action {
            crate::audit::AuditAction::Incident(i) => Some(i),
            _ => None,
        }));
        out
    }
}

/// `AC-D3.2`, at the kernel: the settling posting of a coordinate, replayed straight into the
/// book, is refused as a duplicate. Its identity derives from the coordinate.
#[test]
fn ac_d3_2_a_replayed_settling_posting_is_refused_by_the_kernel() {
    let mut lx = Lx::new();
    let a = empty(&mut lx.fx);
    lx.sim.deposit(crate::id::account_reference(&a), usd(), 25);
    lx.settle();
    let Read::Record(r) = lx.sim.read(0) else {
        panic!("a record")
    };
    let op = inbound_reference(&r.coordinate(1).bytes());
    assert_eq!(lx.state(&op), OpState::Settled);
    let st = lx.fx.ledger.state();
    let asset = *st.registry().get(&usd()).unwrap();
    let issuance = st
        .account(&lx.fx.founded.issuance)
        .unwrap()
        .sub_account(&asset);
    let dest = st.account(&a).unwrap().sub_account(&asset);
    let draft = PostingDraft::balanced(
        PostingMeta::new(PostingKind::Issue, op.to_ref(), 0),
        vec![
            EntryDraft::debit(issuance, NonZeroU64::new(25).unwrap()),
            EntryDraft::credit(dest, NonZeroU64::new(25).unwrap()),
        ],
    )
    .unwrap();
    let applied = lx
        .fx
        .ledger
        .book
        .apply(
            &Unit {
                steps: vec![Step {
                    creations: Vec::new(),
                    chain: vec![draft],
                }],
            },
            99,
        )
        .unwrap();
    assert!(!applied.steps[0].applied);
    assert!(applied.steps[0].events.contains(&EventClass::Duplicate));
    assert_eq!(lx.view(&a), (25, 0));
}

/// `REQ-SO-7`, `REQ-SO-6`: the outbox hands the same bytes under the same identity until the
/// adapter acknowledges them; a repeat of `submit_outbound` is the same instruction; an
/// acknowledgement must name the instruction and come from the adapter.
#[test]
fn req_so_7_the_outbox_hands_the_same_instruction_again() {
    let mut lx = Lx::new();
    let (alice, a) = funded(&mut lx.fx, 100);
    let ctx = lx.withdraw(alice, a, 30, 500);
    let first = lx.fx.ledger.submit_outbound(&ctx, TO).unwrap().value;
    let again = lx.fx.ledger.submit_outbound(&ctx, TO).unwrap().value;
    assert_eq!(first, again);
    assert_eq!(
        lx.fx
            .ledger
            .submit_outbound(&ctx, Destination::Account([1; 32]))
            .map(|_| ()),
        Err(Refusal::InvalidTransition)
    );
    let pending: Vec<OutboundInstruction> = lx.fx.ledger.pending_instructions();
    assert_eq!(pending, vec![first]);
    // A restart re-reads the outbox: the same bytes, the same identity.
    let bytes: Vec<Vec<u8>> = lx
        .fx
        .ledger
        .pending_instructions()
        .iter()
        .map(OutboundInstruction::bytes)
        .collect();
    assert_eq!(bytes, vec![first.bytes()]);
    assert!(lx.sim.instruct(&first));
    assert!(!lx.sim.instruct(&first), "the layer holds one transaction");
    // Acknowledgements: the adapter's, naming this instruction.
    assert_eq!(
        lx.fx
            .ledger
            .acknowledge(WATCHER, ctx.op, first.digest(), 10),
        Err(Refusal::NotAuthorised)
    );
    assert_eq!(
        lx.fx.ledger.acknowledge(ADAPTER, ctx.op, [0; 32], 10),
        Err(Refusal::EvidenceInsufficient)
    );
    assert_eq!(lx.state(&ctx.op), OpState::Reserved);
    let shown = lx
        .fx
        .ledger
        .acknowledge(ADAPTER, ctx.op, first.digest(), 10)
        .unwrap();
    assert_eq!(shown.state, OpState::Submitted);
    assert_eq!(
        lx.fx
            .ledger
            .acknowledge(ADAPTER, ctx.op, first.digest(), 11),
        Ok(shown)
    );
    assert!(lx.fx.ledger.pending_instructions().is_empty());
}

/// The operation's deadline must fall after the expiry is decided (`F-010` §7).
#[test]
fn submit_outbound_needs_a_deadline_after_the_expiry_is_decided() {
    let mut lx = Lx::new();
    let (alice, a) = funded(&mut lx.fx, 100);
    // now 10 + 6 heights × 1 + margin 10 = 26: a deadline of 25 is too early.
    let ctx = lx.withdraw(alice, a, 30, 25);
    assert_eq!(
        lx.fx.ledger.submit_outbound(&ctx, TO).map(|_| ()),
        Err(Refusal::DeadlineRequired)
    );
    assert_eq!(lx.state(&ctx.op), OpState::Reserved);
    assert!(lx.fx.ledger.pending_instructions().is_empty());
    assert_eq!(lx.view(&a), (70, 30));
}

/// An instruction the adapter never acknowledged, once it provably cannot execute, is released:
/// `Reserved → Released`, with no hand-off.
#[test]
fn an_unacknowledged_instruction_is_released_once_it_provably_cannot_execute() {
    let mut lx = Lx::new();
    let (alice, a) = funded(&mut lx.fx, 100);
    let ctx = lx.withdraw(alice, a, 30, 500);
    let i = lx.fx.ledger.submit_outbound(&ctx, TO).unwrap().value;
    // The head below the expiry: nothing.
    lx.fx
        .ledger
        .observe_head(
            ADAPTER,
            FinalisedHead {
                height: WINDOW - 1,
                next_seq: 0,
            },
            &[],
            10,
        )
        .unwrap();
    assert_eq!(lx.state(&ctx.op), OpState::Reserved);
    // From another source: nothing.
    lx.fx
        .ledger
        .observe_head(
            WATCHER,
            FinalisedHead {
                height: 100,
                next_seq: 0,
            },
            &[],
            10,
        )
        .unwrap();
    assert_eq!(lx.state(&ctx.op), OpState::Reserved);
    // Past the expiry, every position since the instruction existed ingested (there are none).
    assert!(i.expiry() <= WINDOW);
    let report = lx
        .fx
        .ledger
        .observe_head(
            ADAPTER,
            FinalisedHead {
                height: WINDOW,
                next_seq: 0,
            },
            &[],
            10,
        )
        .unwrap();
    assert_eq!(report.moved, vec![(ctx.op, OpState::Released)]);
    assert_eq!(lx.view(&a), (100, 0));
}

/// `REQ-IN-4`: a withdrawal whose record a fork removed is watched again, and settles when the
/// layer includes it again.
#[test]
fn req_in_4_an_orphaned_withdrawal_is_watched_again_and_settles_when_reincluded() {
    let mut lx = Lx::new();
    let (alice, a) = funded(&mut lx.fx, 100);
    let ctx = lx.withdraw(alice, a, 30, 500);
    lx.fx.ledger.submit_outbound(&ctx, TO).unwrap();
    lx.cycle();
    lx.sim.produce();
    lx.cycle();
    assert_eq!(lx.state(&ctx.op), OpState::Observed);
    lx.sim.fork(0, 2);
    lx.sim.produce();
    lx.cycle();
    assert_eq!(lx.state(&ctx.op), OpState::Submitted);
    lx.sim.produce();
    lx.sim.produce();
    lx.cycle();
    assert_eq!(lx.state(&ctx.op), OpState::Observed);
    lx.settle();
    assert_eq!(lx.state(&ctx.op), OpState::Settled);
    assert_eq!(
        lx.path(&ctx.op),
        vec![
            OpState::Accepted,
            OpState::Reserved,
            OpState::Submitted,
            OpState::Observed,
            OpState::Orphaned,
            OpState::Submitted,
            OpState::Observed,
            OpState::Final,
            OpState::Settled,
        ]
    );
    assert_eq!(lx.view(&a), (70, 0));
}

/// `REQ-IN-5`: a re-scan names every difference by coordinate, as an incident, and repairs
/// nothing.
#[test]
fn req_in_5_a_rescan_reports_every_difference_by_coordinate() {
    let mut lx = Lx::new();
    let a = empty(&mut lx.fx);
    for n in 1..=3 {
        lx.sim.deposit(crate::id::account_reference(&a), usd(), n);
    }
    lx.settle();
    let digests: Vec<(u64, [u8; 32])> = (0..3)
        .map(|s| match lx.sim.read(s) {
            Read::Record(r) => (s, r.digest),
            other => panic!("{other:?}"),
        })
        .collect();
    // The layer as it shows now: nothing missing, nothing unknown.
    let clean = lx.fx.ledger.rescan(ADAPTER, 0, 3, &digests, 10).unwrap();
    assert!(clean.missing.is_empty() && clean.unknown.is_empty());
    // A layer that shows another record at 1 and none at 2.
    let mut other = digests.clone();
    other[1].1 = [0xEE; 32];
    other.pop();
    let before = lx.fx.ledger.book().root().unwrap();
    let report = lx.fx.ledger.rescan(ADAPTER, 0, 3, &other, 10).unwrap();
    assert_eq!(report.missing, vec![(1, [0xEE; 32])]);
    assert_eq!(report.unknown.len(), 2);
    assert!(
        lx.incidents()
            .iter()
            .any(|i| matches!(i, Incident::Missing { seq: 1, .. }))
    );
    assert_eq!(
        lx.incidents()
            .iter()
            .filter(|i| matches!(i, Incident::Unknown { .. }))
            .count(),
        2
    );
    assert_eq!(lx.fx.ledger.book().root().unwrap(), before);
    assert_eq!(lx.view(&a), (6, 0));
    // Only the adapter re-scans.
    assert_eq!(
        lx.fx.ledger.rescan(WATCHER, 0, 3, &digests, 10).map(|_| ()),
        Err(Refusal::NotAuthorised)
    );
}

/// `REQ-IN-5`, `REQ-RT-1`: a re-scan that finds a difference again reports it again, and the book
/// keeps the one incident it raised; a new difference is still recorded. The index of the
/// differences recorded is derived again from the incidents after an import.
#[test]
fn req_in_5_a_difference_found_again_is_one_incident() {
    let mut lx = Lx::new();
    let a = empty(&mut lx.fx);
    for n in 1..=3 {
        lx.sim.deposit(crate::id::account_reference(&a), usd(), n);
    }
    lx.settle();
    let mut layer: Vec<(u64, [u8; 32])> = (0..3)
        .map(|s| match lx.sim.read(s) {
            Read::Record(r) => (s, r.digest),
            other => panic!("{other:?}"),
        })
        .collect();
    layer[1].1 = [0xEE; 32];
    layer.pop();
    let first = lx.fx.ledger.rescan(ADAPTER, 0, 3, &layer, 10).unwrap();
    let recorded = lx.incidents().len();
    assert_eq!(recorded, 3, "one missing, two unknown");
    for _ in 0..5 {
        let again = lx.fx.ledger.rescan(ADAPTER, 0, 3, &layer, 10).unwrap();
        assert_eq!(
            again, first,
            "the report names every difference, every time"
        );
    }
    assert_eq!(lx.incidents().len(), recorded, "each recorded once");
    // Another record at 1: a new difference, recorded.
    layer[1].1 = [0xEF; 32];
    let other = lx.fx.ledger.rescan(ADAPTER, 0, 3, &layer, 10).unwrap();
    assert_eq!(other.missing, vec![(1, [0xEF; 32])]);
    assert_eq!(lx.incidents().len(), recorded + 1);
    // The index after an import: what it was before, so the differences stay recorded once.
    let s = lx.fx.ledger.state();
    let head = crate::export::AuditHead {
        emitted: s.audit().emitted(),
        head: s.audit().head_hash(),
        shipped: s.audit().shipped(),
    };
    let back = crate::state::State::from_sections(&s.sections(), &head).unwrap();
    let instance = s.settlement().config().unwrap().instance;
    for i in s.settlement().incidents() {
        assert_eq!(
            back.settlement().rescan_recorded(instance, i),
            s.settlement().rescan_recorded(instance, i),
            "{i:?}"
        );
        if matches!(i, Incident::Missing { .. } | Incident::Unknown { .. }) {
            assert!(back.settlement().rescan_recorded(instance, i), "{i:?}");
        }
    }
}

/// `REQ-SA-7`: a range pruned before it was read is recorded as a gap, visibly, and its positions
/// are never marked ingested.
#[test]
fn req_sa_7_a_pruned_range_is_a_gap_and_never_ingested() {
    let mut lx = Lx::new();
    let a = empty(&mut lx.fx);
    for _ in 0..5 {
        lx.sim.deposit(crate::id::account_reference(&a), usd(), 1);
        lx.sim.produce();
    }
    lx.sim.finalise_to(5);
    lx.sim.prune(2);
    lx.cycle();
    let store = lx.fx.ledger.state().settlement();
    assert_eq!(store.gaps().len(), 1);
    let g = store.gaps()[0];
    assert_eq!((g.from, g.to), (0, 2));
    for seq in 0..2 {
        assert!(store.final_at(1, seq).is_none());
    }
    assert!(store.final_at(1, 2).is_some());
    assert!(lx.incidents().iter().any(|i| matches!(i, Incident::Gap(_))));
    assert_eq!(lx.driver.cursor(), 5);
    // The skipped deposits were not credited: the difference stays visible.
    assert_eq!(lx.view(&a), (3, 0));
}

/// `REQ-OP-9`: an execution first seen after the operation expired makes non-inclusion
/// unprovable: `Expired → Needs-Review`, and the reservation stays. Once the record is final,
/// that proof settles it with no human (`REQ-RC-5`, step 1).
#[test]
fn req_op_9_an_execution_seen_after_expiry_goes_to_review() {
    let mut lx = Lx::new();
    let (alice, a) = funded(&mut lx.fx, 100);
    let ctx = lx.withdraw(alice, a, 30, 500);
    lx.fx.ledger.submit_outbound(&ctx, TO).unwrap();
    lx.driver.deliver(&mut lx.fx.ledger, &mut lx.sim, 10);
    lx.sim.produce();
    // The head passes the expiry before the record is read.
    lx.fx
        .ledger
        .observe_head(
            ADAPTER,
            FinalisedHead {
                height: WINDOW + 1,
                next_seq: 1,
            },
            &[],
            10,
        )
        .unwrap();
    assert_eq!(lx.state(&ctx.op), OpState::Expired);
    lx.sim.finalise_to(1);
    lx.cycle();
    assert!(
        lx.incidents()
            .iter()
            .any(|i| matches!(i, Incident::LateEvidence { op, .. } if *op == ctx.op))
    );
    let path: Vec<(OpState, Trigger)> = lx
        .fx
        .ledger
        .operation(&ctx.op)
        .unwrap()
        .transitions()
        .iter()
        .map(|t| (t.to, t.trigger))
        .collect();
    assert!(
        path.iter().any(|(s, _)| *s == OpState::NeedsReview),
        "{path:?}"
    );
    assert_eq!(
        path.last(),
        Some(&(OpState::Settled, Trigger::ProvenOutcome)),
        "{path:?}"
    );
    assert_eq!(lx.view(&a), (70, 0));
}

/// `REQ-OP-9`, amendment 0006 item 3: the layer's refusal, final, with the signing key's nonce
/// showing its transaction included, is a proved rejection. The reservation is released at once,
/// with no review; the refusal stays on record as evidence, reported on the incident channel.
#[test]
fn req_op_9_a_proved_rejection_releases_at_once() {
    let mut lx = Lx::new();
    let (alice, a) = funded(&mut lx.fx, 100);
    let ctx = lx.withdraw(alice, a, 30, 500);
    lx.fx.ledger.submit_outbound(&ctx, TO).unwrap();
    lx.sim.refuse(ctx.op);
    lx.cycle();
    lx.settle();
    assert!(
        lx.incidents()
            .iter()
            .any(|i| matches!(i, Incident::FinalFailure { op, .. } if *op == ctx.op))
    );
    assert!(matches!(
        lx.nonce_fact(&ctx.op),
        Some(NonceFact::Consumed { .. })
    ));
    assert_eq!(lx.state(&ctx.op), OpState::Released);
    let t = lx
        .fx
        .ledger
        .operation(&ctx.op)
        .unwrap()
        .transitions()
        .last()
        .unwrap()
        .clone();
    assert_eq!(
        (t.from, t.to, t.trigger, t.posting),
        (
            OpState::Submitted,
            OpState::Released,
            Trigger::ProvedRejection,
            Some(ledger_kernel::posting::PostingKind::Release)
        )
    );
    assert_eq!(lx.view(&a), (100, 0));
    assert_eq!(lx.fx.ledger.trial_balance(&usd()), Ok(0));
}

/// Amendment 0006 item 3, the other side: a refusal still provisional proves nothing, and neither
/// does a final one whose transaction the key's nonce does not show included. Nothing is
/// released on either.
#[test]
fn req_op_9_a_refusal_without_its_proof_releases_nothing() {
    let mut lx = Lx::new();
    let (ctx, a) = lx.signed(WINDOW);
    let refused = Observation {
        source: ADAPTER,
        coordinate: Coordinate {
            instance: 1,
            seq: 0,
            digest: [0x3F; 32],
        },
        at: 3,
        kind: EventKind::WithdrawRefused,
        payload: Payload(b"BoundExceeded".to_vec()),
        observed_finality: ObservedFinality::Final,
        operation_ref: Some(ctx.op),
        account_ref: None,
        movement: Some(Movement {
            asset: usd(),
            amount: Minor::new(30),
        }),
        anchor: None,
    };
    lx.fx
        .ledger
        .record_observation(refused.clone(), 10)
        .unwrap();
    // Provisional, whatever the submitter claims (`INV-11`): nothing moves.
    assert_eq!(lx.state(&ctx.op), OpState::Submitted);
    assert_eq!(lx.view(&a), (70, 30));
    // Final, but the key's nonce not yet reported: still nothing.
    lx.fx
        .ledger
        .verify(
            CanonicalCheck {
                source: ADAPTER,
                coordinate: refused.coordinate,
                finalised_through: 5,
                still_matches: true,
            },
            10,
        )
        .unwrap();
    assert_eq!(lx.state(&ctx.op), OpState::Submitted);
    assert_eq!(lx.view(&a), (70, 30));
    // The head shows the transaction included: now it is proven, and released at once.
    let report = lx.head(4, &nonce(8));
    assert_eq!(report.moved, vec![(ctx.op, OpState::Released)]);
    assert_eq!(lx.view(&a), (100, 0));
}

/// `INV-23` and `resume`: a settling posting refused at `Final` leaves the operation there; once
/// the cause is cleared, the operator resumes it, and the posting is built from the same
/// finality witness, the executed amount included.
#[test]
fn inv_23_resume_settles_from_the_finality_witness() {
    let mut lx = Lx::new();
    let (alice, a) = funded(&mut lx.fx, 100);
    let ctx = lx.withdraw(alice, a, 30, 500);
    lx.fx.ledger.submit_outbound(&ctx, TO).unwrap();
    lx.cycle();
    // The layer paid out 31: the excess must come from Suspense, which holds nothing yet.
    lx.sim.execute_as(ctx.op, 31);
    lx.settle();
    let o = lx.fx.ledger.operation(&ctx.op).unwrap();
    assert_eq!(o.state(), OpState::Final);
    assert!(o.flagged());
    assert!(lx.incidents().iter().any(|i| matches!(
        i,
        Incident::AmountMismatch { op, .. } if *op == ctx.op
    )));
    assert!(lx.incidents().iter().any(|i| matches!(
        i,
        Incident::SettlementRefused { op, .. } if *op == ctx.op
    )));
    assert_eq!(lx.view(&a), (70, 30));
    let suspense = lx.suspense;
    let issuer = lx.fx.operator();
    let fund = lx.fx.ctx(issuer);
    lx.fx
        .ledger
        .issue(&fund, usd(), suspense, Minor::new(5))
        .unwrap();
    // `resume` is an operator command on `F-013`'s frame: the operator holds its kind.
    let operator = lx.fx.operator();
    super::operator::grant_kinds(
        &mut lx.fx,
        operator.principal,
        &[crate::operator::OperatorOpKind::Resume],
    );
    let ctx_op = Ctx {
        caller: lx.fx.operator(),
        op: lx.fx.op(),
        now: 20,
    };
    assert_eq!(
        lx.fx.ledger.resume(&ctx_op, ctx.op, b"suspense funded"),
        Ok(crate::ledger::lifecycle::Resumed::Moved(OpState::Settled))
    );
    assert_eq!(lx.view(&a), (70, 0));
    assert_eq!(lx.view(&suspense), (4, 0));
    assert_eq!(lx.fx.ledger.trial_balance(&usd()), Ok(0));
}

/// Bring the positions' tally as far as the positions are final, as ticks do.
fn tally_on(fx: &mut Fx) {
    while fx.ledger.tally_behind() {
        fx.ledger.tally_on_tick();
    }
}

/// The positions' tally at its cursor, against the scan of every position below it.
fn assert_tally(fx: &Fx) {
    let (through, held) = fx.ledger.state().settlement().tally();
    assert_eq!(
        *held,
        fx.ledger.state().tally_from_scratch(through),
        "the tally at {through}"
    );
}

/// Finding F18's class, `REQ-PR-5`: the positions' tally counts an operation when it passes its
/// final record, and a settling posting the operation writes later (here, `resume` after the
/// settlement was refused) is added as it is written: the tally is always what a scan of every
/// position below its cursor gives.
#[test]
fn req_pr_5_a_settling_posting_after_the_tally_passed_its_record_is_counted() {
    let mut lx = Lx::new();
    let (alice, a) = funded(&mut lx.fx, 100);
    let ctx = lx.withdraw(alice, a, 30, 500);
    lx.fx.ledger.submit_outbound(&ctx, TO).unwrap();
    lx.cycle();
    lx.sim.execute_as(ctx.op, 31);
    lx.settle();
    assert_eq!(
        lx.fx.ledger.operation(&ctx.op).unwrap().state(),
        OpState::Final
    );
    // The tally passes the withdrawal's final record: counted, nothing settled through it yet.
    tally_on(&mut lx.fx);
    assert!(lx.fx.ledger.state().settlement().is_counted(&ctx.op));
    assert_tally(&lx.fx);
    let before = lx.fx.ledger.state().settlement().tally().1.clone();
    let suspense = lx.suspense;
    let issuer = lx.fx.operator();
    let fund = lx.fx.ctx(issuer);
    lx.fx
        .ledger
        .issue(&fund, usd(), suspense, Minor::new(5))
        .unwrap();
    let operator = lx.fx.operator();
    super::operator::grant_kinds(
        &mut lx.fx,
        operator.principal,
        &[crate::operator::OperatorOpKind::Resume],
    );
    let ctx_op = Ctx {
        caller: lx.fx.operator(),
        op: lx.fx.op(),
        now: 20,
    };
    lx.fx
        .ledger
        .resume(&ctx_op, ctx.op, b"suspense funded")
        .unwrap();
    // The `Redeem` it wrote is in the tally, as the scan finds it.
    assert_ne!(lx.fx.ledger.state().settlement().tally().1, &before);
    assert_tally(&lx.fx);
}

/// Finding F18's class, `REQ-RT-1`, `DEC-6`: a head records what it chose in its call, within
/// its bounds; the replay (`observe_head_chosen`, the core Agent's) takes only instructions in
/// their indexes, in strictly ascending order, within the bounds, and anything else changes
/// nothing (`ERR-Internal`). After a mass expiry the legs are moved `MAX_HEAD_LEGS` a head.
#[test]
fn req_rt_1_a_head_records_its_work_and_replays_only_that() {
    use crate::call::Call;
    use crate::settlement::{HeadWork, MAX_HEAD_LEGS, MAX_HEAD_NONCES};
    let mut lx = Lx::new();
    let legs: Vec<OperationId> = (0..MAX_HEAD_LEGS + 2)
        .map(|_| lx.signed(WINDOW - 1).0.op)
        .collect();
    let (unsigned, _, _) = lx.submitted();
    let head = FinalisedHead {
        height: WINDOW,
        next_seq: 0,
    };
    let rows = |lx: &Lx| -> Vec<OpState> { legs.iter().map(|op| lx.state(op)).collect() };
    let before = rows(&lx);
    let mut sorted = legs.clone();
    sorted.sort();
    for bad in [
        // Not awaiting a nonce: never signed.
        HeadWork {
            nonces: vec![unsigned.op],
            legs: Vec::new(),
        },
        // Out of order.
        HeadWork {
            nonces: vec![sorted[1], sorted[0]],
            legs: Vec::new(),
        },
        // Past the bound.
        HeadWork {
            nonces: Vec::new(),
            legs: sorted[..MAX_HEAD_LEGS + 1].to_vec(),
        },
        // Not an instructed leg at all.
        HeadWork {
            nonces: Vec::new(),
            legs: vec![lx.fx.op()],
        },
    ] {
        assert_eq!(
            lx.fx
                .ledger
                .observe_head_chosen(ADAPTER, head, &nonce(7), 10, bad.clone())
                .unwrap_err(),
            Refusal::Internal,
            "{bad:?}"
        );
        assert_eq!(rows(&lx), before);
    }
    // The first head records every nonce fact it decides, in operation order: more than the legs
    // it could move, so it moves none.
    lx.fx.ledger.record_calls(true);
    let r = lx.head(WINDOW, &nonce(7));
    let calls = lx.fx.ledger.take_calls();
    let [call] = &calls[..] else {
        panic!("{calls:?}");
    };
    let Call::ObserveHead { work, .. } = &call.call else {
        panic!("{call:?}");
    };
    assert_eq!((&work.nonces, work.legs.len()), (&sorted, 0));
    assert!(work.nonces.len() <= MAX_HEAD_NONCES);
    assert!(r.moved.is_empty());
    // The next one, as many legs as it may move: the first opened, here all at once, so the first
    // by reference.
    let r = lx.head(WINDOW, &nonce(7));
    let calls = lx.fx.ledger.take_calls();
    lx.fx.ledger.record_calls(false);
    let [call] = &calls[..] else {
        panic!("{calls:?}");
    };
    let Call::ObserveHead { work, .. } = &call.call else {
        panic!("{call:?}");
    };
    assert_eq!(work.legs, sorted[..MAX_HEAD_LEGS]);
    assert!(work.nonces.is_empty());
    assert_eq!(r.moved.len(), MAX_HEAD_LEGS);
    // The rest wait for the next heads.
    lx.head(WINDOW, &nonce(7));
    lx.head(WINDOW, &nonce(7));
    assert!(legs.iter().all(|op| lx.state(op) == OpState::Released));
}

/// Finding F18's class, `REQ-RT-1`: a finalised head and a re-scan read by key. The head reads
/// the instructions it was given, not the indexes of every leg in flight; the re-scan reads its
/// range by position, not every record ingested.
#[test]
fn req_rt_1_a_head_and_a_rescan_read_no_kind_whole() {
    let mut lx = Lx::new();
    for _ in 0..3 {
        lx.signed(WINDOW - 1);
    }
    let (_, a) = funded(&mut lx.fx, 100);
    lx.sim.deposit(crate::id::account_reference(&a), usd(), 25);
    lx.settle();
    lx.fx.ledger.record_calls(true);
    let _ = lx.fx.ledger.state().take_touched();
    let whole = |fx: &Fx| -> Vec<u8> {
        fx.ledger
            .state()
            .take_touched()
            .into_iter()
            .filter(|t| t.whole)
            .map(|t| t.kind)
            .collect()
    };
    lx.head(WINDOW, &nonce(7));
    assert_eq!(whole(&lx.fx), Vec::<u8>::new(), "the head");
    lx.fx.ledger.rescan(ADAPTER, 0, 4, &[], lx.now).unwrap();
    assert_eq!(whole(&lx.fx), Vec::<u8>::new(), "the re-scan");
    lx.fx.ledger.record_calls(false);
}

// ---------------------------------------------------------------------------
// The signing key's nonce as a release precondition (the owner's ruling of 2026-09-24).

/// The adapter's one signing key in these tests.
const KEY: [u8; 32] = [0x4B; 32];

/// The nonce `KEY` reports at a head.
fn nonce(n: u64) -> [KeyNonce; 1] {
    [KeyNonce { key: KEY, nonce: n }]
}

/// The one transaction signed with `KEY` at nonce 7, includable up to `last_valid`.
fn signing(last_valid: u64) -> SigningRecord {
    SigningRecord::Signed(Signing {
        key: KEY,
        nonce: 7,
        last_valid,
    })
}

impl Lx {
    /// A withdrawal of 30 from a new account holding 100, instructed (expiry `WINDOW`) and
    /// acknowledged.
    fn submitted(&mut self) -> (Ctx, AccountId, OutboundInstruction) {
        let (alice, a) = funded(&mut self.fx, 100);
        let ctx = self.withdraw(alice, a, 30, 500);
        let i = self.fx.ledger.submit_outbound(&ctx, TO).unwrap().value;
        assert_eq!(i.expiry(), WINDOW);
        self.fx
            .ledger
            .acknowledge(ADAPTER, ctx.op, i.digest(), 10)
            .unwrap();
        (ctx, a, i)
    }

    /// [`Lx::submitted`], and its transaction signed ([`signing`]).
    fn signed(&mut self, last_valid: u64) -> (Ctx, AccountId) {
        let (ctx, a, i) = self.submitted();
        self.fx
            .ledger
            .record_signing(ADAPTER, ctx.op, i.digest(), signing(last_valid), 10)
            .unwrap();
        (ctx, a)
    }

    /// The finalised head at `height`, no inbox position written, with `nonces`.
    fn head(&mut self, height: u64, nonces: &[KeyNonce]) -> HeadReport {
        self.fx
            .ledger
            .observe_head(
                ADAPTER,
                FinalisedHead {
                    height,
                    next_seq: 0,
                },
                nonces,
                10,
            )
            .unwrap()
    }

    fn nonce_fact(&self, op: &OperationId) -> Option<NonceFact> {
        self.fx
            .ledger
            .state()
            .settlement()
            .instruction(op)
            .unwrap()
            .nonce
    }
}

/// The ruling, `REQ-SL-4`, `AC-E1.4`: the inbox proves non-inclusion and the signing key's nonce
/// agrees, unmoved at a head at or past the transaction's last valid height: released.
#[test]
fn req_sl_4_a_normal_expiry_with_the_nonce_unconsumed_is_released() {
    let mut lx = Lx::new();
    let (ctx, a) = lx.signed(WINDOW - 1);
    // Below the last valid height an unmoved nonce proves nothing yet.
    lx.head(WINDOW - 2, &nonce(7));
    assert_eq!(lx.nonce_fact(&ctx.op), None);
    assert_eq!(lx.state(&ctx.op), OpState::Submitted);
    let report = lx.head(WINDOW, &nonce(7));
    assert_eq!(report.moved, vec![(ctx.op, OpState::Released)]);
    assert_eq!(
        lx.nonce_fact(&ctx.op),
        Some(NonceFact::Unconsumed { height: WINDOW })
    );
    assert_eq!(
        lx.path(&ctx.op)[2..],
        [OpState::Submitted, OpState::Expired, OpState::Released]
    );
    assert_eq!(lx.view(&a), (100, 0));
}

/// The ruling, `REQ-OP-9`: a head that does not report the key's nonce is no proof. The leg
/// waits at `Expired`, and past its deadline it moves to `Needs-Review`. Nothing is released,
/// whatever the inbox shows; another key's nonce is not this transaction's.
#[test]
fn req_op_9_an_unreported_nonce_releases_nothing() {
    let mut lx = Lx::new();
    let (ctx, a) = lx.signed(WINDOW);
    lx.head(WINDOW, &[]);
    assert_eq!(lx.state(&ctx.op), OpState::Expired);
    lx.head(
        WINDOW + 3,
        &[KeyNonce {
            key: [0x11; 32],
            nonce: 0,
        }],
    );
    assert_eq!(lx.state(&ctx.op), OpState::Expired);
    assert_eq!(lx.nonce_fact(&ctx.op), None);
    assert_eq!(lx.view(&a), (70, 30));
    // Past its deadline it moves to Needs-Review (amendment 0006 item 5): still reserved.
    lx.fx.ledger.tick(501).unwrap();
    assert_eq!(lx.state(&ctx.op), OpState::NeedsReview);
    assert!(
        lx.fx
            .ledger
            .review_queue(501)
            .iter()
            .any(|e| e.op == ctx.op)
    );
    assert_eq!(lx.view(&a), (70, 30));
}

/// The ruling, `ERR-EvidenceInsufficient`: a head that reports one key twice is refused, and
/// changes nothing.
#[test]
fn err_evidence_insufficient_a_head_reporting_a_key_twice_is_refused() {
    let mut lx = Lx::new();
    let (ctx, _) = lx.signed(WINDOW);
    let twice = [
        KeyNonce { key: KEY, nonce: 7 },
        KeyNonce { key: KEY, nonce: 8 },
    ];
    assert_eq!(
        lx.fx
            .ledger
            .observe_head(
                ADAPTER,
                FinalisedHead {
                    height: WINDOW,
                    next_seq: 0,
                },
                &twice,
                10,
            )
            .map(|_| ()),
        Err(Refusal::EvidenceInsufficient)
    );
    assert_eq!(lx.fx.ledger.state().settlement().head(), None);
    assert_eq!(lx.state(&ctx.op), OpState::Submitted);
}

/// A record at `seq` that names `op`, or no operation, ingested and shown final.
fn final_at(lx: &mut Lx, seq: u64, kind: EventKind, op: Option<OperationId>) {
    let coordinate = Coordinate {
        instance: 1,
        seq,
        digest: [0x30 + u8::try_from(seq).unwrap(); 32],
    };
    lx.fx
        .ledger
        .record_observation(
            Observation {
                source: ADAPTER,
                coordinate,
                at: 1,
                kind,
                payload: Payload(b"BoundExceeded".to_vec()),
                observed_finality: ObservedFinality::Final,
                operation_ref: op,
                account_ref: None,
                movement: Some(Movement {
                    asset: usd(),
                    amount: Minor::new(30),
                }),
                anchor: None,
            },
            10,
        )
        .unwrap();
    lx.fx
        .ledger
        .verify(
            CanonicalCheck {
                source: ADAPTER,
                coordinate,
                finalised_through: 1,
                still_matches: true,
            },
            10,
        )
        .unwrap();
}

/// [`Lx::new`] with its ledger at `generation`.
fn at_generation(generation: u64) -> Lx {
    GENERATION.with(|g| g.set(generation));
    let lx = Lx::new();
    GENERATION.with(|g| g.set(0));
    lx
}

/// The finalised head at `height`, `next_seq` positions written, `KEY` at `n`.
fn head_at(lx: &mut Lx, height: u64, next_seq: u64, n: u64) -> HeadReport {
    lx.fx
        .ledger
        .observe_head(ADAPTER, FinalisedHead { height, next_seq }, &nonce(n), 10)
        .unwrap()
}

/// `REQ-OP-9`, `INV-11`: a head whose position is above what the book has taken in proves no
/// non-inclusion, however the instruction stands (signed with its nonce unmoved, never signed,
/// never acknowledged) and however late the head. One missing position is enough to wait; the
/// release comes only with the last one. At the first generation and at the one with the reset
/// guard.
#[test]
fn req_op_9_a_head_above_the_records_taken_in_releases_nothing() {
    for (generation, case) in [0, crate::settlement::SETTLEMENT_EPOCHS]
        .into_iter()
        .flat_map(|g| ["signed", "never signed", "never acknowledged"].map(|c| (g, c)))
    {
        let mut lx = at_generation(generation);
        let (ctx, a) = if case == "never acknowledged" {
            let (alice, a) = funded(&mut lx.fx, 100);
            let ctx = lx.withdraw(alice, a, 30, 500);
            lx.fx.ledger.submit_outbound(&ctx, TO).unwrap();
            (ctx, a)
        } else {
            let (ctx, a, i) = lx.submitted();
            let record = if case == "signed" {
                signing(WINDOW)
            } else {
                SigningRecord::NeverSigned
            };
            lx.fx
                .ledger
                .record_signing(ADAPTER, ctx.op, i.digest(), record, 10)
                .unwrap();
            (ctx, a)
        };
        // Three positions written, none taken in.
        let r = head_at(&mut lx, WINDOW, 3, 7);
        assert!(r.moved.iter().all(|m| m.1 != OpState::Released), "{case}");
        assert_eq!(lx.view(&a), (70, 30), "{case}");
        // Two of the three, the one between them missing: still nothing.
        final_at(&mut lx, 0, EventKind::Anchored, None);
        final_at(&mut lx, 2, EventKind::Anchored, None);
        let r = head_at(&mut lx, WINDOW + 50, 3, 7);
        assert!(r.moved.is_empty(), "{case}");
        assert_eq!(lx.view(&a), (70, 30), "{case}");
        // The last one: now the records prove it.
        final_at(&mut lx, 1, EventKind::Anchored, None);
        let r = head_at(&mut lx, WINDOW + 51, 3, 7);
        assert_eq!(r.moved, vec![(ctx.op, OpState::Released)], "{case}");
        assert_eq!(lx.view(&a), (100, 0), "{case}");
    }
}

/// The positions `[from, to)`, each an anchor's record that names no operation, final.
fn fill(lx: &mut Lx, from: u64, to: u64) {
    for seq in from..to {
        let mut digest = [0x5A; 32];
        digest[..8].copy_from_slice(&seq.to_be_bytes());
        let coordinate = Coordinate {
            instance: 1,
            seq,
            digest,
        };
        lx.fx
            .ledger
            .record_observation(
                Observation {
                    source: ADAPTER,
                    coordinate,
                    at: 1,
                    kind: EventKind::Anchored,
                    payload: Payload::default(),
                    observed_finality: ObservedFinality::Final,
                    operation_ref: None,
                    account_ref: None,
                    movement: None,
                    anchor: None,
                },
                10,
            )
            .unwrap();
        let check = CanonicalCheck {
            source: ADAPTER,
            coordinate,
            finalised_through: 1,
            still_matches: true,
        };
        lx.fx.ledger.verify(check, 10).unwrap();
    }
}

/// `REQ-SL-4`, `REQ-RT-1`: from `BOUNDED_POSITIONS` on, an instruction with more than
/// `MAX_PROOF_POSITIONS` positions up to the head is not proven by the inbox: at its expiry it goes
/// to `Needs-Review`, its amount still reserved, and later heads leave it there. The same head goes
/// on with the others. An earlier rules version decides it as its code did, released, in a book of
/// up to `MAX_CHOSEN_BOOK_POSITIONS`.
#[test]
fn req_sl_4_a_range_over_the_bound_goes_to_review_and_the_head_goes_on() {
    use crate::settlement::{BOUNDED_POSITIONS, MAX_CHOSEN_BOOK_POSITIONS, MAX_PROOF_POSITIONS};
    for generation in 0..=BOUNDED_POSITIONS {
        let most = if generation < BOUNDED_POSITIONS {
            MAX_CHOSEN_BOOK_POSITIONS
        } else {
            1_000
        };
        for positions in [MAX_PROOF_POSITIONS, MAX_PROOF_POSITIONS + 1, most] {
            let case = std::format!("rules version {generation}, {positions} positions");
            let mut lx = at_generation(generation);
            let (long, a) = lx.signed(WINDOW);
            fill(&mut lx, 0, positions - 1);
            head_at(&mut lx, 0, positions - 1, 7);
            let (short, b) = lx.signed(WINDOW);
            fill(&mut lx, positions - 1, positions);
            let r = head_at(&mut lx, WINDOW + 1, positions, 7);
            let over = generation >= BOUNDED_POSITIONS && positions > MAX_PROOF_POSITIONS;
            let (to, held) = if over {
                (OpState::NeedsReview, (70, 30))
            } else {
                (OpState::Released, (100, 0))
            };
            assert_eq!(r.moved.len(), 2, "{case}");
            assert_eq!(lx.state(&long.op), to, "{case}");
            assert_eq!(lx.view(&a), held, "{case}");
            assert_eq!(lx.state(&short.op), OpState::Released, "{case}");
            assert_eq!(lx.view(&b), (100, 0), "{case}");
            let r = head_at(&mut lx, WINDOW + 2, positions, 7);
            assert!(r.moved.is_empty(), "{case}");
            assert_eq!(lx.state(&long.op), to, "{case}");
        }
    }
}

/// The key of the refused withdrawals in the tests of what one head chooses: each has a nonce of
/// its own, so a head shows as many included as it asks for.
const REFUSED_KEY: [u8; 32] = [0x4C; 32];

/// The withdrawals of a new payer each, waiting for a head to end them.
struct Waiting {
    lx: Lx,
    height: u64,
    next_seq: u64,
    /// Whether another transaction has used [`KEY`]'s nonce 7 since.
    reused: bool,
}

impl Waiting {
    fn at(generation: u64) -> Waiting {
        Waiting {
            lx: at_generation(generation),
            height: 0,
            next_seq: 0,
            reused: false,
        }
    }

    /// A withdrawal of 30 opened at `at`, not yet instructed.
    fn opened(&mut self, at: Time) -> (Ctx, AccountId) {
        let (alice, a) = funded(&mut self.lx.fx, 100);
        let ctx = Ctx {
            now: at,
            ..self.lx.fx.ctx(alice)
        };
        let w = Withdrawal {
            payer: a,
            asset: usd(),
            amount: Minor::new(30),
            deadline: Some(100_000),
        };
        self.lx.fx.ledger.withdraw(&ctx, &w).unwrap();
        (ctx, a)
    }

    /// Instructed under the head so far (it expires `WINDOW` blocks later), acknowledged and signed.
    fn sent(&mut self, ctx: &Ctx, key: [u8; 32], nonce: u64) {
        let l = &mut self.lx.fx.ledger;
        let i = l.submit_outbound(ctx, TO).unwrap().value;
        assert_eq!(i.expiry(), self.height + WINDOW);
        l.acknowledge(ADAPTER, ctx.op, i.digest(), 10).unwrap();
        let record = SigningRecord::Signed(Signing {
            key,
            nonce,
            last_valid: i.expiry(),
        });
        l.record_signing(ADAPTER, ctx.op, i.digest(), record, 10)
            .unwrap();
    }

    /// The layer's final record that it refused `op`.
    fn refused(&mut self, op: OperationId) {
        final_at(
            &mut self.lx,
            self.next_seq,
            EventKind::WithdrawRefused,
            Some(op),
        );
        self.next_seq += 1;
    }

    /// The next head: the refused withdrawals of a nonce under `included` are shown included, and
    /// no other is. What it chose, and what it moved.
    fn head(&mut self, included: u64) -> (crate::settlement::HeadWork, Vec<OperationId>) {
        self.height += 1;
        let nonces = [
            KeyNonce {
                key: KEY,
                nonce: 7 + u64::from(self.reused),
            },
            KeyNonce {
                key: REFUSED_KEY,
                nonce: included,
            },
        ];
        let head = FinalisedHead {
            height: self.height,
            next_seq: self.next_seq,
        };
        let l = &mut self.lx.fx.ledger;
        l.record_calls(true);
        let r = l.observe_head(ADAPTER, head, &nonces, 10).unwrap();
        let calls = l.take_calls();
        l.record_calls(false);
        let [call] = &calls[..] else {
            panic!("{calls:?}");
        };
        let crate::call::Call::ObserveHead { work, .. } = &call.call else {
            panic!("{call:?}");
        };
        let mut moved: Vec<OperationId> = r.moved.iter().map(|m| m.0).collect();
        moved.sort();
        moved.dedup();
        (work.clone(), moved)
    }

    fn state(&self, ops: &[OperationId]) -> Vec<OpState> {
        ops.iter().map(|op| self.lx.state(op)).collect()
    }
}

/// The rules versions of the core Agent a host with this choice runs with: the one before the
/// positions' bound, and the one with it.
const BOTH_AGENTS: [u64; 2] = [
    crate::settlement::BOUNDED_POSITIONS - 1,
    crate::settlement::BOUNDED_POSITIONS,
];

fn in_order(ops: &[OperationId]) -> Vec<OperationId> {
    let mut ops = ops.to_vec();
    ops.sort();
    ops
}

/// `REQ-RT-1`: one head moves one kind. Refused withdrawals that are shown included at every head,
/// more than one head releases, do not hold back two that expired: the kind of the one opened
/// first goes, so they wait only for those opened before them.
#[test]
fn req_rt_1_expired_withdrawals_do_not_wait_while_refused_ones_keep_arriving() {
    use crate::settlement::{MAX_CHOSEN_REFUSED as MANY, MAX_HEAD_LEGS};
    let arriving = MANY + 1;
    for generation in BOTH_AGENTS {
        let mut w = Waiting::at(generation);
        let first: Vec<Ctx> = (0..arriving).map(|_| w.opened(20).0).collect();
        let expired: Vec<Ctx> = (0..MAX_HEAD_LEGS).map(|_| w.opened(30).0).collect();
        let later: Vec<Ctx> = (0..2 * arriving).map(|_| w.opened(40).0).collect();
        for ctx in &expired {
            w.sent(ctx, KEY, 7);
        }
        for _ in 0..WINDOW - 1 {
            assert!(w.head(0).1.is_empty());
        }
        let refused: Vec<OperationId> = first.iter().chain(&later).map(|c| c.op).collect();
        for (n, ctx) in first.iter().chain(&later).enumerate() {
            w.sent(ctx, REFUSED_KEY, u64::try_from(n).unwrap());
            w.refused(ctx.op);
        }
        let expired: Vec<OperationId> = expired.iter().map(|c| c.op).collect();
        let shown = |heads: usize| u64::try_from(heads * arriving).unwrap();

        // The refused ones opened first, as many as one head releases beside the nonce facts of the
        // two that expired, which are not moved.
        let room = MANY - expired.len();
        let (work, moved) = w.head(shown(1));
        assert_eq!(moved, in_order(&refused[..room]), "{generation}");
        let both = in_order(&[&refused[..room], &expired[..]].concat());
        assert_eq!((work.nonces, work.legs), (both, Vec::new()));
        // Those left are still the first opened: the next head takes them, with some that arrived.
        let (work, moved) = w.head(shown(2));
        assert_eq!(moved, in_order(&refused[room..room + MANY]), "{generation}");
        assert_eq!((work.nonces, work.legs), (moved, Vec::new()));
        assert_eq!(w.state(&expired), [OpState::Submitted; MAX_HEAD_LEGS]);
        // Now the expired ones, while more refused ones arrive.
        let (work, moved) = w.head(shown(3));
        assert_eq!(moved, in_order(&expired), "{generation}");
        assert_eq!((work.nonces, work.legs), (Vec::new(), moved));
        assert_eq!(w.state(&expired), [OpState::Released; MAX_HEAD_LEGS]);
        // And then the refused ones again, until none is left.
        while !w.head(shown(3)).1.is_empty() {}
        assert!(w.state(&refused).iter().all(|s| *s == OpState::Released));
        assert!(refused.iter().all(|op| {
            let path = w.lx.path(op);
            !path.contains(&OpState::NeedsReview) && !path.contains(&OpState::Expired)
        }));
    }
}

/// `REQ-RT-1`: the other way round. Withdrawals that expire at every head, as many as one head
/// moves, do not hold back one that was refused.
#[test]
fn req_rt_1_a_refused_withdrawal_does_not_wait_while_expired_ones_keep_arriving() {
    use crate::settlement::MAX_HEAD_LEGS;
    let heads = 5;
    for generation in BOTH_AGENTS {
        let mut w = Waiting::at(generation);
        let mut expired = Vec::new();
        let first: Vec<Ctx> = (0..2 * MAX_HEAD_LEGS).map(|_| w.opened(20).0).collect();
        let (refused, payer) = w.opened(30);
        let later: Vec<Ctx> = (2..heads)
            .flat_map(|_| [0; MAX_HEAD_LEGS])
            .map(|_| w.opened(40).0)
            .collect();
        // Two more expire at each of the heads from `WINDOW` on.
        for (n, ctx) in first.iter().chain(&later).enumerate() {
            if n > 0 && n % MAX_HEAD_LEGS == 0 {
                assert!(w.head(0).1.is_empty());
            }
            w.sent(ctx, KEY, 7);
            expired.push(ctx.op);
        }
        w.sent(&refused, REFUSED_KEY, 0);
        w.refused(refused.op);
        while w.height < WINDOW - 1 {
            assert!(w.head(0).1.is_empty());
        }
        // The expired ones opened before it, each with its nonce fact.
        for n in 0..2 {
            let (work, moved) = w.head(1);
            let two = &expired[n * MAX_HEAD_LEGS..(n + 1) * MAX_HEAD_LEGS];
            assert_eq!(moved, in_order(two), "{generation}");
            assert_eq!((work.nonces, work.legs), (moved.clone(), moved));
            assert_eq!(w.lx.state(&refused.op), OpState::Submitted);
        }
        // Then the refused one, with the facts of the two that expired at this head.
        let (work, moved) = w.head(1);
        assert_eq!(moved, [refused.op], "{generation}");
        let two = &expired[2 * MAX_HEAD_LEGS..3 * MAX_HEAD_LEGS];
        let three = in_order(&[two, &[refused.op]].concat());
        assert_eq!((work.nonces, work.legs), (three, Vec::new()));
        assert_eq!(w.lx.view(&payer), (100, 0));
        // And the rest, until none is left.
        for _ in 0..2 * heads {
            w.head(1);
        }
        assert_eq!(w.state(&expired), vec![OpState::Released; expired.len()]);
    }
}

/// `REQ-SL-4`, `REQ-RT-1`: a transaction that can no longer be included leaves its nonce free, and
/// the adapter uses it again once the core has taken the head. So the head that shows it dead
/// decides the fact of every withdrawal the transaction carried, whatever else waits: refused ones
/// opened before them, or more than the legs one head moves. None is read as included later.
#[test]
fn req_sl_4_a_nonce_fact_is_decided_before_the_nonce_is_used_again() {
    use crate::settlement::{MAX_CHOSEN_REFUSED as MANY, MAX_HEAD_LEGS, MAX_HEAD_NONCES};
    for generation in BOTH_AGENTS {
        for (carried, before) in [
            (MAX_HEAD_NONCES, 0),
            (MAX_HEAD_NONCES, MANY),
            (MAX_HEAD_LEGS + 1, MANY),
            (1, MANY),
            (MAX_HEAD_LEGS, 0),
        ] {
            let case = std::format!("{generation}, {carried} carried, {before} refused before");
            let mut w = Waiting::at(generation);
            let refused: Vec<Ctx> = (0..before).map(|_| w.opened(20).0).collect();
            let carried: Vec<Ctx> = (0..carried).map(|_| w.opened(30).0).collect();
            // One transaction: one key, one nonce.
            for ctx in &carried {
                w.sent(ctx, KEY, 7);
            }
            while w.height < WINDOW - 1 {
                assert!(w.head(0).1.is_empty());
            }
            for (n, ctx) in refused.iter().enumerate() {
                w.sent(ctx, REFUSED_KEY, u64::try_from(n).unwrap());
                w.refused(ctx.op);
            }
            let shown = u64::try_from(before).unwrap();
            let (work, _) = w.head(shown);
            assert!(work.nonces.len() <= MAX_HEAD_NONCES, "{case}");
            for ctx in &carried {
                let fact = Some(NonceFact::Unconsumed { height: WINDOW });
                assert_eq!(w.lx.nonce_fact(&ctx.op), fact, "{case}");
            }
            // The nonce is used again: the key's next one moves on.
            w.reused = true;
            for _ in 0..carried.len() + before {
                w.head(shown);
            }
            for ctx in carried.iter().chain(&refused) {
                assert_eq!(w.lx.state(&ctx.op), OpState::Released, "{case}");
                assert!(!w.lx.path(&ctx.op).contains(&OpState::NeedsReview));
            }
        }
    }
}

/// `REQ-RT-1`, `REQ-SL-4`: what a head leaves out stays as it was, whole, and the next head takes
/// it. More refused withdrawals than one head releases, two of them expired too: whether those two
/// were opened last or first, they are released as refused, never moved as expired, which would
/// send a proven refusal to review.
#[test]
fn req_sl_4_a_refused_withdrawal_left_out_of_a_head_is_released_by_the_next() {
    use crate::settlement::MAX_CHOSEN_REFUSED as MANY;
    for (generation, late_at) in BOTH_AGENTS.into_iter().flat_map(|g| [(g, 30), (g, 10)]) {
        let case = std::format!("{generation}, opened at {late_at}");
        let mut w = Waiting::at(generation);
        let in_time: Vec<Ctx> = (0..MANY).map(|_| w.opened(20).0).collect();
        let late: Vec<(Ctx, AccountId)> = (0..2).map(|_| w.opened(late_at)).collect();
        for (n, (ctx, _)) in late.iter().enumerate() {
            w.sent(ctx, REFUSED_KEY, u64::try_from(MANY + n).unwrap());
        }
        while w.height < WINDOW - 1 {
            assert!(w.head(0).1.is_empty());
        }
        for (n, ctx) in in_time.iter().enumerate() {
            w.sent(ctx, REFUSED_KEY, u64::try_from(n).unwrap());
        }
        let ops = |c: Vec<&Ctx>| c.iter().map(|c| c.op).collect::<Vec<_>>();
        let (in_time, two) = (
            ops(in_time.iter().collect()),
            ops(late.iter().map(|l| &l.0).collect()),
        );
        // By when they were opened.
        let all = if late_at < 20 {
            [two, in_time].concat()
        } else {
            [in_time, two].concat()
        };
        for op in &all {
            w.refused(*op);
        }
        let shown = u64::try_from(all.len()).unwrap();
        let (work, moved) = w.head(shown);
        assert_eq!(moved, in_order(&all[..MANY]), "{case}");
        assert_eq!((work.nonces, work.legs), (moved, Vec::new()));
        for op in &all[MANY..] {
            assert_eq!(w.lx.state(op), OpState::Submitted, "{case}");
            assert_eq!(w.lx.nonce_fact(op), None);
        }
        if late_at > 20 {
            assert!(late.iter().all(|l| w.lx.view(&l.1) == (70, 30)));
        }
        let (work, moved) = w.head(shown);
        assert_eq!(moved, in_order(&all[MANY..]), "{case}");
        assert_eq!((work.nonces, work.legs), (moved, Vec::new()));
        for op in &all {
            assert_eq!(
                w.lx.path(op)[2..],
                [OpState::Submitted, OpState::Released],
                "{case}"
            );
        }
        assert!(late.iter().all(|l| w.lx.view(&l.1) == (100, 0)));
    }
}

/// `REQ-RT-1`, `AC-C3.2`: an operation whose release the kernel refused is flagged and waits for a
/// person. However early it was opened, it does not decide the head's kind while others wait.
#[test]
fn req_rt_1_a_flagged_withdrawal_does_not_hold_back_the_rest() {
    for generation in BOTH_AGENTS {
        let mut w = Waiting::at(generation);
        let flagged = w.opened(20).0;
        let expired: Vec<Ctx> = (0..2).map(|_| w.opened(30).0).collect();
        let refused = w.opened(40).0;
        for ctx in expired.iter().chain([&flagged]) {
            w.sent(ctx, KEY, 7);
        }
        while w.height < WINDOW - 1 {
            assert!(w.head(0).1.is_empty());
        }
        w.sent(&refused, REFUSED_KEY, 0);
        w.refused(refused.op);
        w.lx.fx.ledger.flag_for_review(flagged.op);
        let expired: Vec<OperationId> = expired.iter().map(|c| c.op).collect();
        // The nonce facts of three that expired at once leave room for the refused one alone.
        assert_eq!(w.head(1).1, [refused.op], "{generation}");
        assert_eq!(w.head(1).1, in_order(&expired), "{generation}");
        assert_eq!(w.head(1).1, [flagged.op], "{generation}");
    }
}

/// The outbound legs the signals count as left out, as an operator with `ReadSignals` reads them.
fn left_out(lx: &mut Lx) -> u64 {
    let who = lx.fx.person();
    let op = lx.fx.operator();
    let ctx = lx.fx.ctx(op);
    let kinds = NonEmptySet::one(OperatorOpKind::ReadSignals);
    lx.fx
        .ledger
        .grant_operator(&ctx, who.principal, kinds, None, b"to read the signals")
        .unwrap();
    let signals = lx.fx.ledger.signals(&who, lx.now).unwrap();
    signals.outbound_left_out
}

/// `REQ-RT-1`, `REQ-SL-4`, `REQ-OP-6`: what one input reads is limited. Before
/// `BOUNDED_POSITIONS`, past `MAX_CHOSEN_BOOK_POSITIONS`, a head leaves out the legs whose proof
/// reads positions, in every state: each keeps its state, and the signals count it from the first. What needs no positions goes on: another leg's proved rejection. The
/// first heads at `BOUNDED_POSITIONS` pick up what was left out.
#[test]
fn req_sl_4_a_leg_the_heads_leave_out_is_counted_until_the_rules_bound_the_proof() {
    use crate::settlement::{BOUNDED_POSITIONS, MAX_CHOSEN_BOOK_POSITIONS as MOST};
    for generation in 0..BOUNDED_POSITIONS {
        let case = std::format!("rules version {generation}");
        let mut lx = at_generation(generation);
        let next = MOST + 1;
        fill(&mut lx, 0, next - 10);
        head_at(&mut lx, 0, next - 10, 7);
        // Submitted and signed; submitted and never signed; instructed and never acknowledged.
        let (signed, a) = lx.signed(WINDOW);
        let (never, b, i) = lx.submitted();
        lx.fx
            .ledger
            .record_signing(
                ADAPTER,
                never.op,
                i.digest(),
                SigningRecord::NeverSigned,
                10,
            )
            .unwrap();
        let (carol, c) = funded(&mut lx.fx, 100);
        let reserved = lx.withdraw(carol, c, 30, 500);
        lx.fx.ledger.submit_outbound(&reserved, TO).unwrap();
        // One whose refusal is final: its release waits only for its nonce.
        let (refused, d) = lx.signed(WINDOW);
        fill(&mut lx, next - 10, next - 1);
        final_at(
            &mut lx,
            next - 1,
            EventKind::WithdrawRefused,
            Some(refused.op),
        );
        assert_eq!(left_out(&mut lx), 0, "{case}: none is past its expiry");

        let legs = [(signed.op, a), (never.op, b), (reserved.op, c)];
        for height in [WINDOW + 1, WINDOW + 2] {
            let r = head_at(&mut lx, height, next, 8);
            assert!(
                r.moved.iter().all(|(op, _)| *op == refused.op),
                "{case}: {:?}",
                r.moved
            );
            for (op, account) in &legs {
                assert_ne!(lx.state(op), OpState::Released, "{case}");
                assert_eq!(lx.view(account), (70, 30), "{case}");
            }
            assert_eq!(left_out(&mut lx), 3, "{case}");
        }
        assert_eq!(lx.state(&refused.op), OpState::Released, "{case}");
        assert_eq!(lx.view(&d), (100, 0), "{case}");

        // Past their deadline they wait in review, still counted, and heads still leave them out.
        lx.now = 1_000;
        while lx.fx.ledger.tick(lx.now).unwrap().more {}
        let r = head_at(&mut lx, WINDOW + 3, next, 8);
        assert!(r.moved.is_empty(), "{case}");
        for (op, account) in &legs {
            assert_eq!(lx.state(op), OpState::NeedsReview, "{case}");
            assert_eq!(lx.view(account), (70, 30), "{case}");
        }
        assert_eq!(left_out(&mut lx), 3, "{case}");

        // Within the limit, the next heads end them, two at a time, and none is counted.
        lx.fx.ledger.set_generation(BOUNDED_POSITIONS, false);
        assert_eq!(left_out(&mut lx), 0, "{case}");
        head_at(&mut lx, WINDOW + 4, next, 8);
        head_at(&mut lx, WINDOW + 5, next, 8);
        for (op, account) in &legs[1..] {
            assert_eq!(lx.state(op), OpState::Released, "{case}");
            assert_eq!(lx.view(account), (100, 0), "{case}");
        }
    }
}

/// `REQ-RT-1`, `REQ-OP-5`: before `BOUNDED_POSITIONS`, a tick with more than eight final
/// positions to count fires no deadline: those due stay due, and the next tick is due at once,
/// with nothing else arriving. The first tick that finds no more than eight fires them,
/// `max_fires_per_tick` at a time and in their order, as every tick does from `BOUNDED_POSITIONS`.
#[test]
fn req_op_5_deadlines_wait_for_the_count_and_then_all_fire() {
    /// The most positions waiting with which a tick fires deadlines.
    const FEW: u64 = 8;
    use crate::settlement::BOUNDED_POSITIONS;
    const DUE: usize = 20;
    const ARRIVING_TICKS: u64 = 5;
    for generation in 0..=BOUNDED_POSITIONS {
        for arriving in [0, 1, FEW, FEW + 1, 16, 40] {
            let case = std::format!("rules version {generation}, {arriving} arriving");
            let mut lx = at_generation(generation);
            let (who, account) = funded(&mut lx.fx, 1_000);
            let mut due = Vec::new();
            for i in 0..DUE {
                due.push(lx.withdraw(who, account, 1, 100 + i as u64).op);
            }
            let max = lx.fx.ledger.config().max_fires_per_tick;
            let (mut fired, mut next, mut ticks) = (Vec::new(), 0, 0);
            while fired.len() < DUE {
                if ticks < ARRIVING_TICKS {
                    fill(&mut lx, next, next + arriving);
                    next += arriving;
                }
                let behind = next - lx.fx.ledger.state().settlement().tally().0;
                let few = generation >= BOUNDED_POSITIONS || behind <= FEW;
                let a_tick = if few { max } else { 0 };
                lx.now = 1_000 + ticks;
                let t = lx.fx.ledger.tick(lx.now).unwrap();
                assert_eq!(t.moved.len(), a_tick.min(DUE - fired.len()), "{case}");
                assert_eq!(t.more, fired.len() + t.moved.len() < DUE, "{case}");
                fired.extend(t.moved.iter().map(|(op, _)| *op));
                if t.more {
                    assert!(lx.fx.ledger.next_due().unwrap() <= lx.now, "{case}");
                }
                ticks += 1;
                assert!(ticks < 40, "{case}");
            }
            assert_eq!(fired, due, "{case}");
        }
    }
}

/// `REQ-OP-5`: a deadline that waits after the count has caught up is what makes the next tick
/// due, not the positions: the two are told apart here with no position left to count.
#[test]
fn req_op_5_a_deadline_left_out_schedules_the_next_tick_by_itself() {
    let mut lx = at_generation(3);
    let (who, account) = funded(&mut lx.fx, 1_000);
    let op = lx.withdraw(who, account, 1, 100).op;
    fill(&mut lx, 0, 16);
    lx.now = 1_000;
    let t = lx.fx.ledger.tick(lx.now).unwrap();
    assert!(t.moved.is_empty() && t.more);
    assert_eq!(lx.fx.ledger.state().settlement().tally().0, 16);
    let deadline = lx.fx.ledger.state().operations().next_deadline();
    assert_eq!(deadline, Some(100));
    assert!(lx.fx.ledger.next_due().unwrap() <= 100);
    lx.now = 1_001;
    let t = lx.fx.ledger.tick(lx.now).unwrap();
    assert_eq!(t.moved, vec![(op, OpState::NeedsReview)]);
}

/// `REQ-OP-5`, `REQ-OP-2`: a passed deadline ends a plain hold when a tick fires it, not before:
/// until then the hold is captured or released as it was, and once it has fired neither is taken.
/// So a deadline that waits for the count keeps the hold open for as long as it waits.
#[test]
fn req_op_5_a_hold_is_open_until_a_tick_fires_its_deadline() {
    const FEW: u64 = 8;
    use crate::settlement::BOUNDED_POSITIONS;
    #[derive(Clone, Copy, Debug)]
    enum End {
        Capture,
        Release,
    }
    for generation in [0, BOUNDED_POSITIONS - 1, BOUNDED_POSITIONS] {
        for waiting in [None, Some(FEW), Some(FEW + 1)] {
            for end in [End::Capture, End::Release] {
                let case = std::format!("rules version {generation}, {waiting:?}, {end:?}");
                let mut lx = at_generation(generation);
                let (who, payer) = funded(&mut lx.fx, 1_000);
                let payee = lx.fx.person();
                let to = lx.fx.account(&payee, Custody::Owned);
                let hold = lx.fx.ctx(who);
                lx.fx
                    .ledger
                    .reserve_until(&hold, payer, usd(), Minor::new(10), Some(100))
                    .unwrap();
                lx.now = 1_000;
                // `None`: the deadline has passed and no tick has come yet.
                let fired = if let Some(n) = waiting {
                    fill(&mut lx, 0, n);
                    let t = lx.fx.ledger.tick(lx.now).unwrap();
                    let few = generation >= BOUNDED_POSITIONS || n <= FEW;
                    assert_eq!(!t.moved.is_empty(), few, "{case}");
                    few
                } else {
                    false
                };
                let ctx = Ctx {
                    now: lx.now,
                    ..hold
                };
                let r = match end {
                    End::Capture => lx.fx.ledger.capture(&ctx, to, Minor::new(10)).map(|_| ()),
                    End::Release => lx.fx.ledger.release(&ctx).map(|_| ()),
                };
                if fired {
                    let refused = match end {
                        End::Capture => Refusal::InvalidTransition,
                        End::Release => Refusal::ReleaseUnsafe,
                    };
                    assert_eq!(r, Err(refused), "{case}");
                    assert_eq!(lx.view(&payer), (990, 10), "{case}");
                } else {
                    assert_eq!(r, Ok(()), "{case}");
                    assert_eq!(lx.view(&payer).1, 0, "{case}");
                    // The tick that follows finds nothing of it to fire.
                    lx.now += 1;
                    assert!(
                        lx.fx.ledger.tick(lx.now).unwrap().moved.is_empty(),
                        "{case}"
                    );
                }
            }
        }
    }
}

/// `REQ-RT-1`: the ranges of the legs one head proves end at the same position, so two of them that
/// add up to more than `MAX_PROOF_POSITIONS` read no more than that together, each position by its
/// number. An earlier rules version reads them as its own code did, and its package checks the
/// witness so.
#[test]
fn req_rt_1_the_legs_of_one_head_read_their_own_positions() {
    use crate::settlement::{BOUNDED_POSITIONS, MAX_PROOF_POSITIONS};
    for generation in 0..=BOUNDED_POSITIONS {
        let mut lx = at_generation(generation);
        // Final positions of the book that no leg below asks about.
        fill(&mut lx, 0, 30);
        head_at(&mut lx, 0, 30, 7);
        let (first, _) = lx.signed(WINDOW);
        fill(&mut lx, 30, 40);
        head_at(&mut lx, 0, 40, 7);
        let (second, _) = lx.signed(WINDOW);
        let next = 30 + MAX_PROOF_POSITIONS;
        fill(&mut lx, 40, next);
        lx.fx.ledger.record_calls(true);
        let _ = lx.fx.ledger.state().take_touched();
        let r = head_at(&mut lx, WINDOW + 1, next, 7);
        let touched = lx.fx.ledger.state().take_touched();
        lx.fx.ledger.record_calls(false);
        assert_eq!(r.moved.len(), 2);
        for op in [&first.op, &second.op] {
            assert_eq!(lx.state(op), OpState::Released);
        }
        let finals = touched
            .iter()
            .find(|t| t.kind == crate::leaves::kind::FINAL_POSITION)
            .unwrap();
        if generation < BOUNDED_POSITIONS {
            assert!(finals.whole, "rules version {generation}");
        } else {
            assert!(!finals.whole);
            let keys: std::collections::BTreeSet<_> = finals.keys.iter().collect();
            assert_eq!(keys.len() as u64, MAX_PROOF_POSITIONS);
        }
    }
}

/// Amendment 0006 item 3 beside a missing position: a proved rejection does not wait for the
/// other positions. It rests on the operation's own final refusal and on its transaction's nonce,
/// not on the absence of a record.
#[test]
fn req_op_9_a_proved_rejection_does_not_wait_for_other_positions() {
    for generation in [0, crate::settlement::SETTLEMENT_EPOCHS] {
        let mut lx = at_generation(generation);
        let (ctx, a) = lx.signed(WINDOW);
        final_at(&mut lx, 0, EventKind::WithdrawRefused, Some(ctx.op));
        assert_eq!(lx.view(&a), (70, 30));
        let r = head_at(&mut lx, 4, 3, 8);
        assert_eq!(r.moved, vec![(ctx.op, OpState::Released)]);
        assert_eq!(lx.view(&a), (100, 0));
    }
}

/// `INV-11`, the ruling: the deployment's own transaction consumed the key's nonce, while every
/// inbox position it could have written is ingested and none names it (the reader missed its
/// entry). Never released: `Expired → Needs-Review`, with an incident that says the transaction
/// was included but no inbox record names it. A later head cannot undo the fact.
#[test]
fn inv_11_a_nonce_consumed_by_our_own_transaction_is_never_released() {
    let mut lx = Lx::new();
    let (ctx, a) = lx.signed(WINDOW);
    // Included below the expiry: the key's nonce moved past 7.
    lx.head(3, &nonce(8));
    assert_eq!(
        lx.nonce_fact(&ctx.op),
        Some(NonceFact::Consumed { height: 3 })
    );
    let report = lx.head(WINDOW, &nonce(8));
    assert_eq!(report.moved, vec![(ctx.op, OpState::NeedsReview)]);
    assert_eq!(
        lx.path(&ctx.op)[3..],
        [OpState::Expired, OpState::NeedsReview]
    );
    assert!(lx.incidents().contains(&Incident::IncludedWithoutRecord {
        op: ctx.op,
        key: KEY,
        nonce: 7,
    }));
    assert_eq!(lx.view(&a), (70, 30));
    // The fact is kept: a head showing the nonce lower changes nothing.
    lx.head(WINDOW + 4, &nonce(7));
    assert_eq!(
        lx.nonce_fact(&ctx.op),
        Some(NonceFact::Consumed { height: 3 })
    );
    assert_eq!(lx.state(&ctx.op), OpState::NeedsReview);
    assert_eq!(lx.view(&a), (70, 30));
}

/// The ruling, `REQ-SL-4`: the fact is decided at the first head that shows it. Once a head at
/// the transaction's last valid height shows its nonce unmoved, it can never be included; the
/// adapter then gives the nonce to its next transaction, and a later head showing the nonce
/// consumed is that transaction's, not this one's.
#[test]
fn req_sl_4_a_nonce_reused_after_the_transaction_died_is_not_read_as_its_inclusion() {
    let mut lx = Lx::new();
    let (ctx, a) = lx.signed(WINDOW - 2);
    lx.head(WINDOW - 2, &nonce(7));
    assert_eq!(
        lx.nonce_fact(&ctx.op),
        Some(NonceFact::Unconsumed { height: WINDOW - 2 })
    );
    let report = lx.head(WINDOW, &nonce(8));
    assert_eq!(report.moved, vec![(ctx.op, OpState::Released)]);
    assert_eq!(lx.view(&a), (100, 0));
}

/// `INV-13`, the ruling and `F-010` decision 18: a signing is recorded once, only by the adapter,
/// only for the instruction it names, only after the acknowledgement, and never for a
/// transaction whose era outlives the expiry. So the never-acknowledged path, released on the
/// inbox alone, never covers a transaction the adapter signed.
#[test]
fn inv_13_a_signing_is_recorded_once_and_only_after_the_acknowledgement() {
    let mut lx = Lx::new();
    let (alice, a) = funded(&mut lx.fx, 100);
    let ctx = lx.withdraw(alice, a, 30, 500);
    let i = lx.fx.ledger.submit_outbound(&ctx, TO).unwrap().value;
    let d = i.digest();
    assert_eq!(
        lx.fx
            .ledger
            .record_signing(ADAPTER, ctx.op, d, signing(WINDOW), 10),
        Err(Refusal::InvalidTransition)
    );
    lx.fx.ledger.acknowledge(ADAPTER, ctx.op, d, 10).unwrap();
    assert_eq!(
        lx.fx
            .ledger
            .record_signing(WATCHER, ctx.op, d, signing(WINDOW), 10),
        Err(Refusal::NotAuthorised)
    );
    assert_eq!(
        lx.fx
            .ledger
            .record_signing(ADAPTER, ctx.op, [0; 32], signing(WINDOW), 10),
        Err(Refusal::EvidenceInsufficient)
    );
    // An era that outlives the expiry.
    assert_eq!(
        lx.fx
            .ledger
            .record_signing(ADAPTER, ctx.op, d, signing(WINDOW + 1), 10),
        Err(Refusal::EvidenceInsufficient)
    );
    let shown = lx
        .fx
        .ledger
        .record_signing(ADAPTER, ctx.op, d, signing(WINDOW), 10)
        .unwrap();
    assert_eq!(shown.state, OpState::Submitted);
    assert_eq!(
        lx.fx
            .ledger
            .record_signing(ADAPTER, ctx.op, d, signing(WINDOW), 11),
        Ok(shown)
    );
    // One transaction per operation: another nonce, or a tombstone, is refused.
    let other = SigningRecord::Signed(Signing {
        key: KEY,
        nonce: 8,
        last_valid: WINDOW,
    });
    for r in [other, SigningRecord::NeverSigned] {
        assert_eq!(
            lx.fx.ledger.record_signing(ADAPTER, ctx.op, d, r, 11),
            Err(Refusal::EvidenceInsufficient)
        );
    }
}

/// The ruling, `REQ-OP-9`, `F-016` decision 19: an acknowledged instruction the adapter has not
/// accounted for is not released on the inbox alone; once the adapter records that it never
/// signed it (a tombstone), it is, and the core then refuses a signing for it.
#[test]
fn req_op_9_an_acknowledged_instruction_is_released_only_once_its_signing_is_known() {
    let mut lx = Lx::new();
    let (ctx, a, i) = lx.submitted();
    lx.head(WINDOW, &[]);
    assert_eq!(lx.state(&ctx.op), OpState::Expired);
    assert_eq!(lx.view(&a), (70, 30));
    // Past the expiry, a transaction can no longer be recorded as signed.
    assert_eq!(
        lx.fx
            .ledger
            .record_signing(ADAPTER, ctx.op, i.digest(), signing(WINDOW), 10),
        Err(Refusal::InvalidTransition)
    );
    lx.fx
        .ledger
        .record_signing(ADAPTER, ctx.op, i.digest(), SigningRecord::NeverSigned, 10)
        .unwrap();
    let report = lx.head(WINDOW + 1, &[]);
    assert_eq!(report.moved, vec![(ctx.op, OpState::Released)]);
    assert_eq!(lx.view(&a), (100, 0));
    assert_eq!(
        lx.fx
            .ledger
            .record_signing(ADAPTER, ctx.op, i.digest(), signing(WINDOW), 10),
        Err(Refusal::EvidenceInsufficient)
    );
}

// ------------------------------------------------------------------ the chained generation

/// Run `f` with [`Lx::new`] at the chained generation (`T-043-07`).
fn chained(f: impl FnOnce()) {
    GENERATION.with(|g| g.set(crate::settlement::CHAINED_SETTLEMENT));
    f();
    GENERATION.with(|g| g.set(0));
}

/// `T-043-07`, `REQ-SA-7`: at the chained generation a pruned range is still a gap, never
/// ingested, and raised; but it is an audit record and the end of the highest gap, and the
/// book's gaps and incidents leaves stay empty.
#[test]
fn t043_07_a_gap_is_an_audit_record_and_the_gap_end() {
    chained(|| {
        let mut lx = Lx::new();
        let a = empty(&mut lx.fx);
        for _ in 0..5 {
            lx.sim.deposit(crate::id::account_reference(&a), usd(), 1);
            lx.sim.produce();
        }
        lx.sim.finalise_to(5);
        lx.sim.prune(2);
        lx.cycle();
        let store = lx.fx.ledger.state().settlement();
        assert!(store.gaps().is_empty(), "no gap in the book's list");
        assert!(
            store.incidents().is_empty(),
            "no incident in the book's state"
        );
        assert_eq!(store.gap_end(), 2);
        for seq in 0..2 {
            assert!(store.final_at(1, seq).is_none());
        }
        let gap = lx
            .fx
            .ledger
            .state()
            .audit()
            .outbox()
            .find(|r| {
                matches!(
                    r.action,
                    crate::audit::AuditAction::Incident(Incident::Gap(_))
                )
            })
            .cloned()
            .expect("the gap's audit record");
        assert_eq!(gap.class, crate::audit::AuditClass::SettlementIncident);
        assert!(
            gap.subject
                .contains(&crate::audit::AuditSubject::Identity(ADAPTER.identity()))
        );
        assert_eq!(lx.driver.cursor(), 5);
        assert_eq!(lx.view(&a), (3, 0));
    });
}

/// `T-043-07`: at the chained generation an incident is one audit record of its batch, of the
/// settlement-incident class, carrying the incident whole, and the book's incidents leaf does
/// not grow.
#[test]
fn t043_07_an_incident_is_an_audit_record_and_no_leaf() {
    chained(|| {
        let mut lx = Lx::new();
        let o = Observation {
            source: ADAPTER,
            coordinate: Coordinate {
                instance: 1,
                seq: 0,
                digest: [7; 32],
            },
            at: 1,
            kind: EventKind::Withdrawn,
            payload: Payload::default(),
            observed_finality: ObservedFinality::Provisional,
            operation_ref: None,
            account_ref: None,
            movement: None,
            anchor: None,
        };
        let before = lx.fx.ledger.state().audit().emitted();
        assert_eq!(
            lx.fx.ledger.record_observation(o.clone(), 10),
            Err(Refusal::ObservationUnassociated)
        );
        let state = lx.fx.ledger.state();
        assert!(state.settlement().incidents().is_empty());
        assert!(state.settlement().ingested(&o.coordinate).is_some());
        assert_eq!(state.audit().emitted(), before + 1);
        let r = state.audit().outbox().last().unwrap();
        assert_eq!(r.class, crate::audit::AuditClass::SettlementIncident);
        assert_eq!(
            r.action,
            crate::audit::AuditAction::Incident(Incident::Unassociated {
                coordinate: o.coordinate
            })
        );
        assert!(r.authorities.is_empty(), "no principal asked for it");
        assert_eq!(r.at, 10);
        // The record reads back from its encoding.
        assert_eq!(
            crate::audit::AuditRecord::decode(&r.encode()).as_ref(),
            Some(r)
        );
    });
}

/// `T-043-07`: `proof` gives the same answers at the chained generation, the end of the highest
/// gap in place of the gaps' list, over the tests above whose outcome a finalised head's proof
/// decides.
#[test]
fn t043_07_proof_answers_the_same_with_the_gap_end() {
    chained(|| {
        an_unacknowledged_instruction_is_released_once_it_provably_cannot_execute();
        req_in_4_an_orphaned_withdrawal_is_watched_again_and_settles_when_reincluded();
        req_op_9_an_execution_seen_after_expiry_goes_to_review();
        req_op_9_a_proved_rejection_releases_at_once();
        req_op_9_a_refusal_without_its_proof_releases_nothing();
        inv_23_resume_settles_from_the_finality_witness();
        req_sl_4_a_normal_expiry_with_the_nonce_unconsumed_is_released();
        req_op_9_an_unreported_nonce_releases_nothing();
        inv_11_a_nonce_consumed_by_our_own_transaction_is_never_released();
        req_sl_4_a_nonce_reused_after_the_transaction_died_is_not_read_as_its_inclusion();
        req_op_9_an_acknowledged_instruction_is_released_only_once_its_signing_is_known();
        a_gap_over_the_expiry_interval_makes_non_inclusion_unprovable();
    });
}

/// `REQ-SA-7`, `REQ-OP-9`, `AC-E1.5`: a gap over the interval from the instruction to its expiry
/// makes non-inclusion unprovable: `Expired`, then `Needs-Review`, never `Released`. At both
/// generations (`t043_07_proof_answers_the_same_with_the_gap_end`).
#[test]
fn a_gap_over_the_expiry_interval_makes_non_inclusion_unprovable() {
    let mut lx = Lx::new();
    let (alice, a) = funded(&mut lx.fx, 100);
    let c = empty(&mut lx.fx);
    let ctx = lx.withdraw(alice, a, 40, 500);
    lx.fx.ledger.submit_outbound(&ctx, TO).unwrap();
    lx.cycle();
    lx.sim.drop_instruction(ctx.op);
    // Records the driver never reads: the layer finalises and prunes them first.
    for _ in 0..(WINDOW + 4) {
        lx.sim.deposit(crate::id::account_reference(&c), usd(), 1);
        lx.sim.produce();
    }
    let best = lx.sim.best();
    lx.sim.finalise_to(best);
    lx.sim.prune(1);
    lx.cycle();
    assert_eq!(lx.state(&ctx.op), OpState::NeedsReview);
    let path = lx.path(&ctx.op);
    assert_eq!(
        &path[path.len() - 2..],
        &[OpState::Expired, OpState::NeedsReview]
    );
    assert_eq!(lx.view(&a), (60, 40));
}

/// The generation rule, at the witness: a generation-0 head whose proof decides an instruction
/// reads only what the code before `F-043` read. The code of generation 0 refuses a witness that
/// holds a leaf kind it does not know, so the gap end (kind 37) must not be read; at the chained
/// generation it is.
#[test]
fn t043_07_a_generation_0_head_reads_no_gap_end() {
    for chained in [false, true] {
        let mut lx = Lx::new();
        if chained {
            lx.fx
                .ledger
                .set_generation(crate::settlement::CHAINED_SETTLEMENT, false);
        }
        let (alice, a) = funded(&mut lx.fx, 100);
        let ctx = lx.withdraw(alice, a, 30, 500);
        lx.fx.ledger.submit_outbound(&ctx, TO).unwrap();
        lx.fx.ledger.record_calls(true);
        let _ = lx.fx.ledger.state().take_touched();
        let report = lx
            .fx
            .ledger
            .observe_head(
                ADAPTER,
                FinalisedHead {
                    height: WINDOW,
                    next_seq: 0,
                },
                &[],
                10,
            )
            .unwrap();
        assert_eq!(report.moved, vec![(ctx.op, OpState::Released)]);
        let kinds: Vec<u8> = lx
            .fx
            .ledger
            .state()
            .take_touched()
            .iter()
            .map(|t| t.kind)
            .collect();
        assert!(kinds.contains(&crate::leaves::kind::GAPS), "{kinds:?}");
        assert_eq!(
            kinds.contains(&crate::leaves::kind::GAP_END),
            chained,
            "generation {}: {kinds:?}",
            u8::from(chained)
        );
    }
}

/// A withdrawal of 40 from a new account, submitted, whose instruction the layer drops; then a
/// gap `[gap_from, gap_to)` recorded at generation 0 and, if `switch`, the switch to the chained
/// generation (the gap list moved to the gap end); then a finalised head past the expiry. The
/// operation's path.
fn decided_after_a_gap(gap_from: u64, gap_to: u64, head_before: u64, switch: bool) -> Vec<OpState> {
    let mut lx = Lx::new();
    let (alice, a) = funded(&mut lx.fx, 100);
    lx.fx
        .ledger
        .observe_head(
            ADAPTER,
            FinalisedHead {
                height: 1,
                next_seq: head_before,
            },
            &[],
            10,
        )
        .unwrap();
    let ctx = lx.withdraw(alice, a, 40, 500);
    let i = lx.fx.ledger.submit_outbound(&ctx, TO).unwrap().value;
    assert_eq!(
        lx.fx
            .ledger
            .state()
            .settlement()
            .instruction(&ctx.op)
            .unwrap()
            .from_seq,
        head_before
    );
    lx.fx
        .ledger
        .record_gap(
            ADAPTER,
            crate::settlement::Gap {
                from: gap_from,
                to: gap_to,
                reason: crate::settlement::GapReason::Unreadable,
            },
            10,
        )
        .unwrap();
    if switch {
        lx.fx.ledger.set_generation(0, true);
        lx.fx.ledger.switch_settlement().unwrap();
        lx.fx
            .ledger
            .set_generation(crate::settlement::CHAINED_SETTLEMENT, false);
        let s = lx.fx.ledger.state().settlement();
        assert!(s.gaps().is_empty() && s.incidents().is_empty());
        assert_eq!(s.gap_end(), gap_to);
    }
    lx.fx
        .ledger
        .observe_head(
            ADAPTER,
            FinalisedHead {
                height: i.expiry() + 1,
                next_seq: gap_to.max(head_before),
            },
            &[],
            10,
        )
        .unwrap();
    // The head has passed the gap, and no position outside it is unread: the inbox proves
    // non-inclusion unless the gap covers the instruction's range.
    lx.path(&ctx.op)
}

/// `T-043-08`: `proof` answers the same for a book whose gaps moved to the gap end at the
/// switch as it did over the list: a gap after the instruction makes non-inclusion unprovable,
/// one wholly before it changes nothing.
#[test]
fn t043_08_proof_answers_the_same_after_the_move() {
    let mut released = 0;
    for (from, to, head) in [
        (0, 4, 0),
        (2, 6, 2),
        (3, 6, 2),
        (1, 5, 3),
        (0, 2, 2),
        (0, 1, 3),
    ] {
        assert_eq!(
            decided_after_a_gap(from, to, head, false),
            decided_after_a_gap(from, to, head, true),
            "gap [{from}, {to}), instruction from {head}"
        );
        released += usize::from(
            decided_after_a_gap(from, to, head, true).last() == Some(&OpState::Released),
        );
    }
    assert_eq!(
        released, 2,
        "the two gaps wholly before the instruction release it"
    );
}

/// `T-043-08`: the move at the switch writes one audit record per incident, with the
/// justification that it was moved, and empties both leaves; a book with neither writes
/// nothing, and no input but the switching one moves anything.
#[test]
fn t043_08_the_move_at_the_switch() {
    let mut lx = Lx::new();
    let before = lx.fx.ledger.state().audit().emitted();
    lx.fx.ledger.set_generation(0, true);
    lx.fx.ledger.switch_settlement().unwrap();
    assert_eq!(
        lx.fx.ledger.state().audit().emitted(),
        before,
        "nothing to move"
    );

    let mut lx = Lx::new();
    let g = crate::settlement::Gap {
        from: 2,
        to: 5,
        reason: crate::settlement::GapReason::Unreadable,
    };
    lx.fx.ledger.record_gap(ADAPTER, g, 10).unwrap();
    assert_eq!(lx.incidents(), vec![Incident::Gap(g)]);
    // Not the switching input: nothing moves.
    lx.fx.ledger.set_generation(0, false);
    lx.fx.ledger.switch_settlement().unwrap();
    assert_eq!(lx.fx.ledger.state().settlement().gaps().len(), 1);
    let before = lx.fx.ledger.state().audit().emitted();
    lx.fx.ledger.set_generation(0, true);
    lx.fx.ledger.switch_settlement().unwrap();
    // Once only.
    lx.fx.ledger.switch_settlement().unwrap();
    let state = lx.fx.ledger.state();
    assert_eq!(state.audit().emitted(), before + 1);
    let r = state.audit().outbox().last().unwrap();
    assert_eq!(
        r.action,
        crate::audit::AuditAction::Incident(Incident::Gap(g))
    );
    assert_eq!(
        r.justification.as_ref().map(|j| j.as_bytes()),
        Some(crate::audit::MOVED_TO_AUDIT)
    );
    assert_eq!(state.settlement().gap_end(), 5);
    assert!(state.settlement().gaps().is_empty() && state.settlement().incidents().is_empty());
}

/// An observation of nothing the book knows, at position `seq`: an `Unassociated` incident.
fn unassociated(seq: u64) -> Observation {
    Observation {
        source: ADAPTER,
        coordinate: Coordinate {
            instance: 1,
            seq,
            digest: [seq as u8; 32],
        },
        at: 1,
        kind: EventKind::Withdrawn,
        payload: Payload::default(),
        observed_finality: ObservedFinality::Provisional,
        operation_ref: None,
        account_ref: None,
        movement: None,
        anchor: None,
    }
}

/// `T-043-08`: a gap the book's gaps leaf holds with no `Gap` incident of its own (none should
/// exist; the earlier generations wrote both) still reaches the audit trail at the switch, and
/// raises the gap end; a gap with its incident is recorded once, from the incident.
#[test]
fn t043_08_a_gap_without_its_incident_is_recorded_at_the_switch() {
    let mut lx = Lx::new();
    let lone = crate::settlement::Gap {
        from: 7,
        to: 11,
        reason: crate::settlement::GapReason::Pruned,
    };
    let paired = crate::settlement::Gap {
        from: 2,
        to: 5,
        reason: crate::settlement::GapReason::Unreadable,
    };
    lx.fx.ledger.record_gap(ADAPTER, paired, 10).unwrap();
    lx.fx
        .ledger
        .state
        .commit(&[crate::state::Write::Settlement(
            crate::settlement::store::SettlementWrite::Gap(lone),
        )])
        .unwrap();
    assert_eq!(lx.fx.ledger.state().settlement().gaps().len(), 2);
    assert_eq!(lx.incidents(), vec![Incident::Gap(paired)]);
    let before = lx.fx.ledger.state().audit().emitted();
    lx.fx.ledger.set_generation(0, true);
    lx.fx.ledger.switch_settlement().unwrap();
    let state = lx.fx.ledger.state();
    let moved: Vec<Incident> = state
        .audit()
        .outbox()
        .filter(|r| r.audit_seq >= before)
        .map(|r| match r.action {
            crate::audit::AuditAction::Incident(i) => i,
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(moved, vec![Incident::Gap(lone), Incident::Gap(paired)]);
    assert_eq!(state.settlement().gap_end(), 11);
    assert!(state.settlement().gaps().is_empty() && state.settlement().incidents().is_empty());
}

/// `T-043-08`: one input moves at most one chunk of the incidents an earlier generation kept,
/// however many adapter calls it holds; the next input moves the next.
#[test]
fn t043_08_one_chunk_an_input() {
    let mut lx = Lx::new();
    let n = crate::ledger::settlement::MOVE_PER_INPUT as u64 + 8;
    for seq in 0..n {
        let _ = lx.fx.ledger.record_observation(unassociated(seq), 10);
    }
    assert_eq!(
        lx.fx.ledger.state().settlement().incidents().len() as u64,
        n
    );
    lx.fx
        .ledger
        .set_generation(crate::settlement::CHAINED_SETTLEMENT, false);
    lx.fx.ledger.set_input(100);
    lx.fx.ledger.move_incidents(10).unwrap();
    lx.fx.ledger.move_incidents(10).unwrap();
    assert_eq!(lx.fx.ledger.state().settlement().incidents().len(), 8);
    lx.fx.ledger.set_input(101);
    lx.fx.ledger.move_incidents(10).unwrap();
    assert!(lx.fx.ledger.state().settlement().incidents().is_empty());
}

// ------------------------------------------------------------------ a kept replica's reopen

/// The store rebuilt from its leaves alone, as a host's kept service store holds them
/// (`T-031-25`, aledgent#129): the same leaves and the same sections.
fn reopens(s: &crate::state::State) {
    let back = crate::state::State::from_whole_leaves(s.all_leaves(), &s.chain_head()).unwrap();
    assert!(back.all_leaves() == s.all_leaves(), "the same leaves");
    assert!(back.sections() == s.sections(), "the same sections");
}

/// The digests the layer shows at positions `0..n`.
fn layer(lx: &Lx, n: u64) -> Vec<(u64, [u8; 32])> {
    (0..n)
        .map(|s| match lx.sim.read(s) {
            Read::Record(r) => (s, r.digest),
            other => panic!("{other:?}"),
        })
        .collect()
}

/// `T-031-25` (aledgent#129), `T-043-06`: a record ingested from the chained generation on is not
/// indexed by its inbox position, as one ingested before it is; an import derives the index for
/// every record, so the store rebuilt from a kept replica's leaves keeps the replica's own, and
/// reopens a book that ingested at both generations. A position indexed with no record ingested
/// there is refused.
#[test]
fn t_031_25_a_book_that_ingested_at_both_generations_reopens() {
    let mut lx = Lx::new();
    let a = empty(&mut lx.fx);
    lx.sim.deposit(crate::id::account_reference(&a), usd(), 1);
    lx.settle();
    lx.fx.ledger.set_input(1);
    lx.fx.ledger.set_generation(0, true);
    lx.fx.ledger.switch_settlement().unwrap();
    lx.fx
        .ledger
        .set_generation(crate::settlement::CHAINED_SETTLEMENT, false);
    lx.sim.deposit(crate::id::account_reference(&a), usd(), 2);
    lx.settle();
    assert_eq!(lx.view(&a), (3, 0));
    let s = lx.fx.ledger.state();
    assert_eq!(s.settlement().all_ingested().count(), 2);
    assert_eq!(
        s.leaf_count_of(crate::leaves::kind::INGESTED_AT),
        1,
        "the record ingested before the chained generation only"
    );
    reopens(s);
    // A position indexed with a digest ingested nowhere.
    let mut forged = s.all_leaves();
    let at = forged
        .iter()
        .position(|(k, _, _)| *k == crate::leaves::kind::INGESTED_AT)
        .unwrap();
    *forged[at].2.last_mut().unwrap() ^= 1;
    assert!(crate::state::State::from_whole_leaves(forged, &s.chain_head()).is_err());
}

/// `T-031-25` (aledgent#129), `T-043-08`: the switch to the chained generation moves the incidents
/// an earlier one kept to the audit trail and leaves the index of the re-scan differences recorded
/// as it is; an import derives that index from the incidents, so the store rebuilt from a kept
/// replica's leaves keeps the replica's own. Before the switch, a difference among the incidents
/// that the index does not hold is refused.
#[test]
fn t_031_25_re_scan_differences_moved_at_the_switch_reopen() {
    let mut lx = Lx::new();
    let a = empty(&mut lx.fx);
    for n in 1..=3 {
        lx.sim.deposit(crate::id::account_reference(&a), usd(), n);
    }
    lx.settle();
    let mut shown = layer(&lx, 3);
    shown[1].1 = [0xEE; 32];
    shown.pop();
    lx.fx.ledger.rescan(ADAPTER, 0, 3, &shown, 10).unwrap();
    assert_eq!(lx.incidents().len(), 3, "one missing, two unknown");
    let s = lx.fx.ledger.state();
    reopens(s);
    let mut fewer = s.all_leaves();
    let at = fewer
        .iter()
        .position(|(k, _, _)| *k == crate::leaves::kind::RESCAN_RECORDED)
        .unwrap();
    fewer.remove(at);
    assert!(crate::state::State::from_whole_leaves(fewer, &s.chain_head()).is_err());
    lx.fx.ledger.set_input(1);
    lx.fx.ledger.set_generation(0, true);
    lx.fx.ledger.switch_settlement().unwrap();
    let s = lx.fx.ledger.state();
    assert!(
        s.settlement().incidents().is_empty(),
        "moved to the audit trail"
    );
    assert_eq!(
        s.leaf_count_of(crate::leaves::kind::RESCAN_RECORDED),
        3,
        "the index left as it is"
    );
    reopens(s);
}

/// A `Redeem` grant from `owner` to `to` over `account`, with the bounds given.
fn redeem_grant(
    fx: &mut Fx,
    owner: Caller,
    to: &Caller,
    account: AccountId,
    per_operation: Option<u64>,
    per_window: Option<u64>,
    counterparties: Option<AccountId>,
) -> GrantId {
    let ctx = fx.ctx(owner);
    fx.ledger
        .grant_authority(
            &ctx,
            GrantRequest {
                kind: GrantKind::Delegated,
                principal: to.principal,
                subject: Subject::Account(account),
                ops: NonEmptySet::one(OperationKind::Redeem),
                per_operation: per_operation.map(nz),
                per_window: per_window.map(|limit| Window {
                    length: NonZeroU64::new(1_000_000).unwrap(),
                    limit: nz(limit),
                }),
                assets: None,
                counterparties: counterparties.map(NonEmptySet::one),
                parent: None,
                expires: None,
            },
        )
        .unwrap()
        .value
}

/// A ledger at [`crate::eval::BOUNDED_TRANSITIONS`] with Alice's account holding 100 000, and Bob,
/// who holds no authority over it yet.
fn bounded_book() -> (Lx, Caller, AccountId, Caller) {
    let mut lx = Lx::new();
    lx.fx
        .ledger
        .set_generation(crate::eval::BOUNDED_TRANSITIONS, false);
    let (alice, a) = funded(&mut lx.fx, 100_000);
    let bob = lx.fx.person();
    (lx, alice, a, bob)
}

/// The window counter of `grant` in the first window, in USD.
fn redeem_window(grant: GrantId) -> crate::authority::WindowKey {
    crate::authority::WindowKey {
        grant,
        window: 0,
        asset: usd(),
    }
}

const BOBS: Destination = Destination::Account([0xB0; 32]);

/// `REQ-AG-2`, `AC-G1.3`: a delegate bounded to 10 per operation cannot name the destination of
/// the owner's reserved withdrawal of 50 000. It is `ERR-BoundExceeded`, nothing is instructed, and
/// the owner still names her own.
#[test]
fn ac_g1_3_a_bounded_delegate_cannot_direct_another_principals_reserved_withdrawal() {
    let (mut lx, alice, a, bob) = bounded_book();
    redeem_grant(&mut lx.fx, alice, &bob, a, Some(10), None, None);
    let w = lx.withdraw(alice, a, 50_000, 500);
    assert_eq!(lx.state(&w.op), OpState::Reserved);
    let as_bob = Ctx {
        caller: bob,
        op: w.op,
        now: 10,
    };
    assert_eq!(
        lx.fx.ledger.submit_outbound(&as_bob, BOBS).map(|_| ()),
        Err(Refusal::BoundExceeded)
    );
    assert!(lx.fx.ledger.pending_instructions().is_empty());
    assert_eq!(lx.state(&w.op), OpState::Reserved);
    let i = lx.fx.ledger.submit_outbound(&w, TO).unwrap().value;
    assert_eq!(i.destination(), TO);
    assert_eq!(i.amount().get().get(), 50_000);
    assert_eq!(lx.view(&a), (50_000, 50_000));
}

/// `REQ-AG-2`, `AC-G4.1`: the other bounds hold too. A window too small for the reserved amount,
/// and a counterparty bound that leaves out the issuance counterparty, each refuse a delegate that
/// did not reserve the leg.
#[test]
fn ac_g4_1_a_delegates_window_and_counterparty_bounds_hold_when_it_names_a_destination() {
    let (mut lx, alice, a, bob) = bounded_book();
    let g = redeem_grant(&mut lx.fx, alice, &bob, a, None, Some(1_000), None);
    let w = lx.withdraw(alice, a, 5_000, 500);
    let as_bob = Ctx {
        caller: bob,
        op: w.op,
        now: 10,
    };
    assert_eq!(
        lx.fx.ledger.submit_outbound(&as_bob, BOBS).map(|_| ()),
        Err(Refusal::BoundExceeded)
    );
    assert_eq!(lx.fx.ledger.state().used(&redeem_window(g)), Minor::ZERO);

    let (mut lx, alice, a, bob) = bounded_book();
    let elsewhere = empty(&mut lx.fx);
    redeem_grant(&mut lx.fx, alice, &bob, a, None, None, Some(elsewhere));
    let w = lx.withdraw(alice, a, 5, 500);
    let as_bob = Ctx {
        caller: bob,
        op: w.op,
        now: 10,
    };
    assert_eq!(
        lx.fx.ledger.submit_outbound(&as_bob, BOBS).map(|_| ()),
        Err(Refusal::BoundExceeded)
    );
    assert!(lx.fx.ledger.pending_instructions().is_empty());
}

/// `REQ-AG-2`: a delegate whose bounds cover the owner's reserved withdrawal names its
/// destination, and that is charged to its window once: a repeat returns the same instruction
/// although the window is now used up, and the next withdrawal it did not reserve is refused.
#[test]
fn req_ag_2_a_covering_delegate_names_the_destination_charged_to_its_window_once() {
    let (mut lx, alice, a, bob) = bounded_book();
    let g = redeem_grant(&mut lx.fx, alice, &bob, a, Some(50_000), Some(50_000), None);
    let w = lx.withdraw(alice, a, 50_000, 500);
    let as_bob = Ctx {
        caller: bob,
        op: w.op,
        now: 10,
    };
    let i = lx.fx.ledger.submit_outbound(&as_bob, BOBS).unwrap().value;
    assert_eq!(i.destination(), BOBS);
    assert_eq!(
        lx.fx.ledger.state().used(&redeem_window(g)),
        Minor::new(50_000)
    );
    // A repeat by the same caller to the same destination returns the same instruction, and
    // charges nothing more.
    let again = lx.fx.ledger.submit_outbound(&as_bob, BOBS).unwrap().value;
    assert_eq!(again, i);
    assert_eq!(
        lx.fx.ledger.state().used(&redeem_window(g)),
        Minor::new(50_000)
    );
    // The window is used up: the next of the owner's withdrawals is not Bob's to direct.
    let next = lx.withdraw(alice, a, 1, 500);
    let as_bob = Ctx {
        caller: bob,
        op: next.op,
        now: 10,
    };
    assert_eq!(
        lx.fx.ledger.submit_outbound(&as_bob, BOBS).map(|_| ()),
        Err(Refusal::BoundExceeded)
    );
    assert_eq!(lx.fx.ledger.pending_instructions().len(), 1);
}

/// `REQ-AG-2`: a delegate names the destination of its own withdrawal under the grant it withdrew
/// under, and repeats it, although reserving it used its whole window, which is not charged again;
/// the owner names the destination of a delegate's withdrawal, owner authority having no bounds.
#[test]
fn req_ag_2_the_initiator_within_its_grant_and_the_owner_name_the_destination() {
    let (mut lx, alice, a, bob) = bounded_book();
    let g = redeem_grant(&mut lx.fx, alice, &bob, a, Some(10), Some(10), None);
    let w = lx.withdraw(bob, a, 10, 500);
    assert_eq!(lx.fx.ledger.state().used(&redeem_window(g)), Minor::new(10));
    let i = lx.fx.ledger.submit_outbound(&w, BOBS).unwrap().value;
    assert_eq!(i.amount().get().get(), 10);
    let again = lx.fx.ledger.submit_outbound(&w, BOBS).unwrap().value;
    assert_eq!(again, i);
    assert_eq!(lx.fx.ledger.state().used(&redeem_window(g)), Minor::new(10));

    let (mut lx, alice, a, bob) = bounded_book();
    redeem_grant(&mut lx.fx, alice, &bob, a, Some(10), None, None);
    let w = lx.withdraw(bob, a, 10, 500);
    let as_alice = Ctx {
        caller: alice,
        op: w.op,
        now: 10,
    };
    let i = lx.fx.ledger.submit_outbound(&as_alice, TO).unwrap().value;
    assert_eq!(i.destination(), TO);
    let again = lx.fx.ledger.submit_outbound(&as_alice, TO).unwrap().value;
    assert_eq!(again, i);
}

/// `REQ-AG-2`: from [`crate::eval::BOUNDED_TRANSITIONS`] on, the initiator is held to the grant it
/// holds now. Bob withdraws 5 000 under a grant of 10 000 per operation, which the owner then
/// revokes and replaces with one of 10 per operation: he can no longer name the destination of the
/// 5 000, nothing is instructed and nothing is charged, and the owner still names hers. Under the
/// rules version before, the submission was accepted, as that code decided it.
#[test]
fn req_ag_2_the_initiator_is_held_to_the_grant_it_holds_now() {
    for (rules, held) in [
        (crate::eval::BOUNDED_TRANSITIONS, true),
        (crate::eval::BOUNDED_TRANSITIONS - 1, false),
    ] {
        let (mut lx, alice, a, bob) = bounded_book();
        lx.fx.ledger.set_generation(rules, false);
        let g1 = redeem_grant(&mut lx.fx, alice, &bob, a, Some(10_000), None, None);
        let w = lx.withdraw(bob, a, 5_000, 500);
        let ctx = lx.fx.ctx(alice);
        lx.fx.ledger.revoke_authority(&ctx, g1).unwrap();
        let g2 = redeem_grant(&mut lx.fx, alice, &bob, a, Some(10), Some(10), None);
        let submitted = lx.fx.ledger.submit_outbound(&w, BOBS).map(|a| a.value);
        if held {
            assert_eq!(submitted, Err(Refusal::BoundExceeded));
            assert!(lx.fx.ledger.pending_instructions().is_empty());
            assert_eq!(lx.state(&w.op), OpState::Reserved);
            assert_eq!(lx.fx.ledger.state().used(&redeem_window(g2)), Minor::ZERO);
            let as_alice = Ctx {
                caller: alice,
                op: w.op,
                now: 10,
            };
            let i = lx.fx.ledger.submit_outbound(&as_alice, TO).unwrap().value;
            assert_eq!(i.destination(), TO);
        } else {
            assert_eq!(submitted.unwrap().amount().get().get(), 5_000);
            let record = lx.fx.ledger.state().transitions(&w.op).last().unwrap();
            assert_eq!(record.authorities[0].grant, Some(g2));
            assert_eq!(lx.fx.ledger.state().used(&redeem_window(g2)), Minor::ZERO);
        }
        assert_eq!(lx.fx.ledger.pending_instructions().len(), 1);
    }
}

/// `REQ-AG-2`: an initiator whose current grant covers the withdrawal still names its destination
/// under a grant other than the one it withdrew under, charged to the new grant's window once (the
/// withdrawal charged only the old one's), and a repeat returns the same instruction.
#[test]
fn req_ag_2_an_initiator_whose_current_grant_covers_the_withdrawal_submits() {
    let (mut lx, alice, a, bob) = bounded_book();
    let g1 = redeem_grant(&mut lx.fx, alice, &bob, a, Some(10_000), None, None);
    let w = lx.withdraw(bob, a, 5_000, 500);
    let ctx = lx.fx.ctx(alice);
    lx.fx.ledger.revoke_authority(&ctx, g1).unwrap();
    let g2 = redeem_grant(&mut lx.fx, alice, &bob, a, Some(5_000), Some(5_000), None);
    let i = lx.fx.ledger.submit_outbound(&w, BOBS).unwrap().value;
    assert_eq!(i.amount().get().get(), 5_000);
    let record = lx.fx.ledger.state().transitions(&w.op).last().unwrap();
    assert_eq!(record.authorities[0].grant, Some(g2));
    assert_eq!(
        lx.fx.ledger.state().used(&redeem_window(g2)),
        Minor::new(5_000)
    );
    let again = lx.fx.ledger.submit_outbound(&w, BOBS).unwrap().value;
    assert_eq!(again, i);
    assert_eq!(
        lx.fx.ledger.state().used(&redeem_window(g2)),
        Minor::new(5_000)
    );
}

/// The rules-version rule (amendment 0033): an input of a rules version before
/// [`crate::eval::BOUNDED_TRANSITIONS`] is decided as that code decided it, with no amount and no
/// counterparty, so a recorded book replays to the same state.
#[test]
fn before_bounded_transitions_a_submission_is_decided_as_before() {
    let (mut lx, alice, a, bob) = bounded_book();
    lx.fx
        .ledger
        .set_generation(crate::eval::BOUNDED_TRANSITIONS - 1, false);
    let g = redeem_grant(&mut lx.fx, alice, &bob, a, Some(10), Some(10), Some(a));
    let w = lx.withdraw(alice, a, 50_000, 500);
    let as_bob = Ctx {
        caller: bob,
        op: w.op,
        now: 10,
    };
    let i = lx.fx.ledger.submit_outbound(&as_bob, BOBS).unwrap().value;
    assert_eq!(i.destination(), BOBS);
    assert_eq!(lx.fx.ledger.state().used(&redeem_window(g)), Minor::ZERO);
    assert_eq!(lx.view(&a), (50_000, 50_000));
}
