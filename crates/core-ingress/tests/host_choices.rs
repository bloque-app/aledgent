// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! What the host chooses for a head and a tick before [`BOUNDED_POSITIONS`] (`REQ-RT-1`,
//! `REQ-SL-4`, `REQ-OP-5`): the choice is in each input's recorded call, the Agent commits what the
//! call says, and the log replays from genesis, whatever a host would choose now. The upgrade to
//! [`BOUNDED_POSITIONS`] picks up what was left out.

#[path = "../../core-binding/tests/common/mod.rs"]
mod common;
// Shared with the late payment's own tests, which use the rest of it.
#[allow(dead_code)]
mod late_payment;

use common::*;
use late_payment::*;

use core_binding::host::{AgentPort, NativePort, ReplicaStores};
use core_binding::hot::Limits;
use core_ingress::core::{Founding, claimed_code_map, roll_forward_agent};
use ledger_core::asset::Minor;
use ledger_core::call::Call;
use ledger_core::id::OperationId;
use ledger_core::identity::IdentityKind;
use ledger_core::ledger::settle_adapter::AdapterInput;
use ledger_core::ledger::settlement::Withdrawal;
use ledger_core::ledger::{Ctx, FEW_BEHIND, MAX_FIRES_BEHIND};
use ledger_core::lifecycle::State;
use ledger_core::principal::{Caller, Verifier};
use ledger_core::settlement::{
    BOUNDED_POSITIONS, Destination, EventKind, FinalisedHead, KeyNonce, MAX_CHOSEN_BOOK_POSITIONS,
    MAX_CHOSEN_REFUSED, MAX_HEAD_LEGS, SettlementConfig, Signing, SigningRecord, SourceId,
};

const WINDOW: u64 = 1_000;

fn upgrade(fx: &mut Fx<NativePort>) {
    let source = HeldCode::default();
    let g = fx.driver.writer().generation;
    let h = source.version(g + 1);
    let checked = core_binding::staging::fetch(&source, &h, g).unwrap();
    fx.driver.port_mut().stage_code(checked).unwrap();
    let n = fx.driver.seq() + 2;
    let c = fx.ctx(fx.operator());
    fx.replica.upgrade(&c, h, n, b"the next version").unwrap();
    fx.synced();
    let _ = fx.person();
    assert_eq!(fx.driver.writer().generation, g + 1);
}

fn adapter_of(fx: &mut Fx<NativePort>) -> Caller {
    let ctx = fx.ctx(fx.operator());
    let kind = IdentityKind::Organisation;
    let o = fx
        .replica
        .open_identity(&ctx, kind, None, Verifier::new(vec![9]))
        .unwrap()
        .value;
    fx.synced();
    let adapter = Caller::new(o.identity, o.credential);
    let ctx = fx.ctx(fx.operator());
    let config = SettlementConfig {
        authoritative: SourceId::of_identity(&adapter.principal),
        instance: 1,
        suspense: None,
        inbound_deadline: 1_000_000,
        expiry_window: WINDOW,
        block_time: 1,
        finality_margin: 1,
    };
    fx.replica.configure_settlement(&ctx, config).unwrap();
    fx.synced();
    supporting(fx, adapter);
    adapter
}

/// The legs the last input's recorded head names, or the deadlines its recorded tick does.
fn chosen(fx: &Fx<NativePort>) -> usize {
    let entry = fx.archive.last().unwrap();
    entry
        .calls
        .iter()
        .find_map(|c| match c {
            Call::ObserveHead { work, .. } => Some(work.legs.len()),
            Call::Tick { due, .. } => Some(due.len()),
            _ => None,
        })
        .expect("a head or a tick, with its choice")
}

#[test]
fn req_rt_1_what_the_host_leaves_out_is_in_the_log_and_the_log_replays() {
    const DUE: usize = 10;
    let mut fx = Fx::native();
    let who = adapter_of(&mut fx);
    while fx.driver.writer().generation < BOUNDED_POSITIONS - 1 {
        upgrade(&mut fx);
    }
    let source = SourceId::of_identity(&who.principal);
    let (owner, payer) = fx.funded(1_000);
    let mut seq = 0;
    let deposits = |fx: &mut Fx<NativePort>, seq: &mut u64, n: u64| {
        for _ in 0..n {
            shown(fx, who, *seq, EventKind::Deposited, (None, Some(payer)), 1);
            *seq += 1;
        }
    };
    let head = |fx: &mut Fx<NativePort>, height: u64, next_seq: u64| {
        let head = FinalisedHead { height, next_seq };
        let now = fx.now;
        let r = fx.replica.observe_head(source, head, &[], now).unwrap();
        fx.synced();
        r.moved.len()
    };
    deposits(&mut fx, &mut seq, MAX_CHOSEN_BOOK_POSITIONS - 20);
    head(&mut fx, 1, seq);
    // Withdrawals never signed, and reservations, all with a deadline that passes.
    let mut legs: Vec<OperationId> = Vec::new();
    for _ in 0..DUE {
        let ctx = fx.ctx(owner);
        let w = Withdrawal {
            payer,
            asset: usd(),
            amount: Minor::new(1),
            deadline: Some(ctx.now + 100_000),
        };
        fx.replica.withdraw(&ctx, &w).unwrap();
        fx.synced();
        let to = Destination::Account([0x77; 32]);
        fx.replica.submit_outbound(&ctx, to).unwrap();
        fx.synced();
        legs.push(ctx.op);
    }
    // The count is caught up, then more positions than a tick passes with every deadline.
    while fx.replica.state().settlement().tally().0 < seq {
        fx.now += 1;
        let now = fx.now;
        let before = fx.replica.state().settlement().tally().0;
        fx.replica.tick(now).unwrap();
        fx.synced();
        assert!(fx.replica.state().settlement().tally().0 > before);
    }
    deposits(&mut fx, &mut seq, 30);
    assert!(seq > MAX_CHOSEN_BOOK_POSITIONS);

    // The heads leave every withdrawal out.
    assert_eq!(head(&mut fx, 2 * WINDOW, seq), 0);
    assert_eq!(chosen(&fx), 0);

    // The deadlines wait while the count is far behind, and then all fire, the earliest first.
    fx.now += 200_000;
    let mut fired = Vec::new();
    while fired.len() < DUE {
        let behind = seq - fx.replica.state().settlement().tally().0;
        fx.now += 1;
        let now = fx.now;
        let moved = fx.replica.tick(now).unwrap().moved;
        fx.synced();
        // A chosen operation already in review moves nothing: it is marked overdue.
        assert!(moved.len() <= chosen(&fx));
        if behind > FEW_BEHIND {
            assert_eq!(chosen(&fx), MAX_FIRES_BEHIND);
        }
        fired.extend(moved.into_iter().map(|(op, _)| op));
        assert!(now < 300_000, "every deadline fires");
    }
    assert_eq!(fired, legs);
    assert_eq!(head(&mut fx, 2 * WINDOW + 1, seq), 0);
    for op in &legs {
        assert_eq!(
            fx.replica.operation(op).unwrap().state(),
            State::NeedsReview
        );
    }

    // At the next rules version the heads end them, two at a time.
    upgrade(&mut fx);
    for height in (2 * WINDOW + 2..).take(DUE.div_ceil(2)) {
        assert_eq!(head(&mut fx, height, seq), 2);
    }
    for op in &legs {
        assert_eq!(fx.replica.operation(op).unwrap().state(), State::Released);
    }

    replays(&fx);
}

/// `REQ-RT-1`, `REQ-CS-7`: with refused and expired withdrawals waiting at once, each head's
/// recorded call names one kind, the Agent releases what it names and the next head the rest, and
/// the log replays.
#[test]
fn req_rt_1_a_head_ends_one_kind_and_the_log_replays() {
    const REFUSED: usize = MAX_CHOSEN_REFUSED + 1;
    let (kept, shown_key) = ([0x4B; 32], [0x4C; 32]);
    let mut fx = Fx::native();
    let who = adapter_of(&mut fx);
    while fx.driver.writer().generation < BOUNDED_POSITIONS - 1 {
        upgrade(&mut fx);
    }
    let source = SourceId::of_identity(&who.principal);
    let mut opened = Vec::new();
    for _ in 0..MAX_HEAD_LEGS + REFUSED {
        let (owner, payer) = fx.funded(100);
        let ctx = fx.ctx(owner);
        let w = Withdrawal {
            payer,
            asset: usd(),
            amount: Minor::new(30),
            deadline: Some(ctx.now + 1_000_000),
        };
        fx.replica.withdraw(&ctx, &w).unwrap();
        fx.synced();
        opened.push(ctx);
    }
    let (expired, refused) = opened.split_at(MAX_HEAD_LEGS);
    let send = |fx: &mut Fx<NativePort>, ctx: &Ctx, key: [u8; 32], nonce: u64| {
        let to = Destination::Account([0x77; 32]);
        let i = fx.replica.submit_outbound(ctx, to).unwrap().value;
        fx.synced();
        let (op, instruction) = (ctx.op, i.digest());
        adapter(fx, who, AdapterInput::Acknowledge { op, instruction });
        let record = SigningRecord::Signed(Signing {
            key,
            nonce,
            last_valid: i.expiry(),
        });
        let sign = AdapterInput::Sign {
            op,
            instruction,
            record,
        };
        adapter(fx, who, sign);
    };
    let head = |fx: &mut Fx<NativePort>, height: u64, next_seq: u64| {
        let nonces = [
            KeyNonce {
                key: kept,
                nonce: 7,
            },
            KeyNonce {
                key: shown_key,
                nonce: next_seq,
            },
        ];
        let now = fx.now;
        let head = FinalisedHead { height, next_seq };
        let r = fx.replica.observe_head(source, head, &nonces, now).unwrap();
        fx.synced();
        let work = fx
            .archive
            .last()
            .unwrap()
            .calls
            .iter()
            .find_map(|c| match c {
                Call::ObserveHead { work, .. } => Some(work.clone()),
                _ => None,
            });
        let work = work.expect("the head's recorded work");
        let mut moved: Vec<OperationId> = r.moved.iter().map(|m| m.0).collect();
        moved.sort();
        moved.dedup();
        (work.nonces, work.legs, moved)
    };
    for ctx in expired {
        send(&mut fx, ctx, kept, 7);
    }
    head(&mut fx, WINDOW / 2, 0);
    for (n, ctx) in refused.iter().enumerate() {
        let seq = u64::try_from(n).unwrap();
        send(&mut fx, ctx, shown_key, seq);
        let kind = EventKind::WithdrawRefused;
        shown(&mut fx, who, seq, kind, (Some(ctx.op), None), 30);
    }
    let next = u64::try_from(REFUSED).unwrap();
    let ops = |c: &[Ctx]| c.iter().map(|c| c.op).collect::<Vec<_>>();
    // The two opened first have expired; then the refused, as many as one head releases at a time.
    let two = ops(expired);
    let (most, last) = (
        ops(&refused[..MAX_CHOSEN_REFUSED]),
        ops(&refused[MAX_CHOSEN_REFUSED..]),
    );
    assert_eq!(head(&mut fx, WINDOW, next), (two.clone(), two.clone(), two));
    assert_eq!(
        head(&mut fx, WINDOW + 1, next),
        (most.clone(), Vec::new(), most)
    );
    assert_eq!(
        head(&mut fx, WINDOW + 2, next),
        (last.clone(), Vec::new(), last)
    );
    for ctx in &opened {
        let state = fx.replica.operation(&ctx.op).unwrap().state();
        assert_eq!(state, State::Released);
    }
    replays(&fx);
}

/// The archive replays from genesis to the same log.
fn replays(fx: &Fx<NativePort>) {
    let founding = Founding {
        genesis: genesis(),
        op: op(0),
        at: 1,
        keys: keys(),
        limits: Limits::DEFAULT,
        genesis_roots: None,
    };
    let map = claimed_code_map(&mut NativePort::new(), &founding, &fx.archive).unwrap();
    let mut port = NativePort::new();
    port.code_map = map.versions();
    let (_, rolled) = roll_forward_agent(port, &founding, &fx.archive, &ReplicaStores::Memory)
        .unwrap_or_else(|e| panic!("the history replays: {e}"));
    assert_eq!(rolled.log_head, fx.archive.last().unwrap().log_hash());
}

/// `REQ-RT-1`, `REQ-OP-5`, `REQ-CS-7`: a tick in a batch chooses its deadlines on the book as the
/// inputs before it in the batch left it. Positions that arrive in the same batch count, so eight
/// more on top of eight waiting leave every deadline out, and what is committed is the same with
/// one input per invocation.
#[test]
fn req_rt_1_a_tick_in_a_batch_counts_the_positions_before_it() {
    const DUE: usize = 3;
    // The positions waiting when the batch starts, and those it brings before its tick.
    for (waiting, brought) in [(0, 8), (0, 9), (1, 8), (8, 0), (8, 1), (8, 8), (9, 0)] {
        let mut runs = Vec::new();
        for batched in [true, false] {
            let case = format!("{waiting} waiting, {brought} brought, batched: {batched}");
            let mut fx = Fx::native();
            let who = adapter_of(&mut fx);
            while fx.driver.writer().generation < BOUNDED_POSITIONS - 1 {
                upgrade(&mut fx);
            }
            let (owner, payer) = fx.funded(1_000);
            for _ in 0..DUE {
                let ctx = fx.ctx(owner);
                fx.replica
                    .reserve_until(&ctx, payer, usd(), Minor::new(1), Some(ctx.now + 100_000))
                    .unwrap();
                fx.synced();
            }
            for seq in 0..waiting {
                shown(
                    &mut fx,
                    who,
                    seq,
                    EventKind::Deposited,
                    (None, Some(payer)),
                    1,
                );
            }
            fx.now += 200_000;
            let now = fx.now;
            let entries = fx.archive.len();
            for seq in waiting..waiting + brought {
                for input in observed(who, seq, payer) {
                    let ctx = fx.ctx(who);
                    fx.replica.adapter(&ctx, input).unwrap();
                    if batched {
                        fx.driver.stage(&mut fx.replica, Vec::new()).unwrap();
                    } else {
                        fx.synced();
                    }
                }
            }
            let moved = fx.replica.tick(now).unwrap().moved.len();
            if batched {
                fx.driver.stage(&mut fx.replica, Vec::new()).unwrap();
                let inputs = usize::try_from(2 * brought + 1).unwrap();
                assert_eq!(fx.driver.staged(), inputs, "{case}: one batch");
                assert_eq!(fx.driver.flush().unwrap().len(), inputs, "{case}");
                let new = fx.driver.take_entries();
                fx.archive.extend(new);
                fx.driver.archived();
            } else {
                fx.synced();
            }
            assert_eq!(chosen(&fx), moved, "{case}");
            let few = waiting + brought <= 8;
            assert_eq!(moved, if few { DUE } else { 0 }, "{case}");
            let logs: Vec<_> = fx.archive[entries..].iter().map(|e| e.log_hash()).collect();
            runs.push((moved, logs));
        }
        assert_eq!(runs[0], runs[1], "{waiting} waiting, {brought} brought");
    }
}

/// `REQ-OP-5`, `REQ-SL-4`: four withdrawals are paid while the core is stopped past their
/// deadlines. When it starts, the one input the adapter had sent and the one tick ingress keeps
/// waiting come first, both from before the stop, and the adapter's others follow one at a time.
/// The first tick at the present time fires the deadline of every withdrawal whose record it does
/// not have yet, unless more than eight positions wait: then it fires none, and those whose record
/// comes before the next tick never go to review. What a withdrawal in review holds stays held
/// until its own record settles it, and the money leaves once.
#[test]
fn req_op_5_withdrawals_paid_while_the_core_was_stopped_all_settle() {
    use ledger_core::ledger::settle_adapter::AdapterInput;
    use ledger_core::settlement::{Movement, Observation, Signing, SigningRecord};
    const PAID: usize = 4;
    const STOPPED_FOR: u64 = 11 * 60_000;
    // The deposits of 1 at the positions before the payments, and the withdrawals settled before
    // the first tick at the present time.
    let cases = [0, 5, 9].into_iter();
    for (deposits, before) in cases.flat_map(|d| (0..=PAID).map(move |b| (d, b))) {
        let case = format!("{deposits} deposits, {before} settled before the tick");
        let mut fx = Fx::native();
        let who = adapter_of(&mut fx);
        while fx.driver.writer().generation < BOUNDED_POSITIONS - 1 {
            upgrade(&mut fx);
        }
        let (owner, payer) = fx.funded(100);
        let mut legs = Vec::new();
        for _ in 0..PAID {
            let ctx = fx.ctx(owner);
            let op = ctx.op;
            let w = Withdrawal {
                payer,
                asset: usd(),
                amount: Minor::new(10),
                deadline: Some(ctx.now + 300_000),
            };
            fx.replica.withdraw(&ctx, &w).unwrap();
            fx.synced();
            let to = Destination::Account([0x77; 32]);
            let sent = fx.replica.submit_outbound(&ctx, to).unwrap().value;
            fx.synced();
            let instruction = sent.digest();
            adapter(&mut fx, who, AdapterInput::Acknowledge { op, instruction });
            let record = SigningRecord::Signed(Signing {
                key: std::array::from_fn(|i| op.as_bytes()[i % 16]),
                nonce: 0,
                last_valid: sent.expiry(),
            });
            let sign = AdapterInput::Sign {
                op,
                instruction,
                record,
            };
            adapter(&mut fx, who, sign);
            legs.push(op);
        }
        // What the adapter reports, in the layer's order: two inputs a position.
        let mut inputs = Vec::new();
        for seq in 0..deposits + PAID {
            let [observe, check] = observed(who, u64::try_from(seq).unwrap(), payer);
            let AdapterInput::Observe(o) = observe else {
                unreachable!("the first of the two observes")
            };
            let o = match seq.checked_sub(deposits) {
                None => o,
                Some(paid) => Observation {
                    kind: EventKind::Withdrawn,
                    operation_ref: Some(legs[paid]),
                    account_ref: None,
                    movement: Some(Movement {
                        asset: usd(),
                        amount: Minor::new(10),
                    }),
                    ..o
                },
            };
            inputs.extend([AdapterInput::Observe(o), check]);
        }
        let later = inputs.split_off((2 * (deposits + before)).max(1));
        let mut inputs = inputs.into_iter();
        let in_review = |fx: &Fx<NativePort>, op: &OperationId| {
            let o = fx.replica.operation(op).unwrap();
            o.transitions().iter().any(|t| t.to == State::NeedsReview)
        };
        // Of the payer's money: what it can spend, and what is held.
        let money = |fx: &Fx<NativePort>| {
            let b = fx.replica.balances(&owner, &payer, &usd(), fx.now).unwrap();
            (b.available, b.reserved)
        };

        // Logged before the stop, decided after it.
        adapter(&mut fx, who, inputs.next().unwrap());
        let stopped_at = fx.now;
        assert!(fx.replica.tick(stopped_at).unwrap().moved.is_empty());
        fx.synced();

        fx.now += STOPPED_FOR;
        for input in inputs {
            adapter(&mut fx, who, input);
        }
        let counted = fx.replica.state().settlement().tally().0;
        assert_eq!(counted, 0, "{case}");
        let now = fx.now;
        let moved = fx.replica.tick(now).unwrap().moved;
        fx.synced();
        let fired: Vec<_> = moved.iter().map(|(op, _)| *op).collect();
        let few = deposits + before <= 8;
        assert_eq!(fired, legs[if few { before } else { PAID }..], "{case}");
        for (i, op) in legs.iter().enumerate() {
            assert_eq!(in_review(&fx, op), few && i >= before, "{case}: {i}");
        }
        // Settled or not, in review or not, only what was paid and counted has left.
        let credited = i128::try_from(deposits).unwrap();
        let open = 10 * i128::try_from(PAID - before).unwrap();
        assert_eq!(money(&fx), (60 + credited, open), "{case}");

        for input in later {
            let (available, _) = money(&fx);
            adapter(&mut fx, who, input);
            assert_eq!(money(&fx).0, available, "{case}: nothing is given back");
        }
        for (i, op) in legs.iter().enumerate() {
            let state = fx.replica.operation(op).unwrap().state();
            assert_eq!(state, State::Settled, "{case}: {i}");
            assert_eq!(in_review(&fx, op), few && i >= before, "{case}: {i}");
        }
        // Nothing is left to fire, and the money left once.
        fx.now += 1;
        let now = fx.now;
        assert!(fx.replica.tick(now).unwrap().moved.is_empty(), "{case}");
        fx.synced();
        assert_eq!(money(&fx), (60 + credited, 0), "{case}");
    }
}
