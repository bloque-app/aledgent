// Copyright (c) 2026 Pagos Cube LLC
// SPDX-License-Identifier: Apache-2.0 OR MIT
//! What an account's status changes of a settling posting (`INV-9`, `REQ-LA-7`, `T-010-14`): which
//! accounts a deposit credits, and that a withdrawal ends whatever its payer's status is. Over the
//! real kernel and the settlement store.

use super::operator::staff;
use super::resolution::{
    ADAPTER, TO, at, available, check, cite, coordinate, funded_in, record, req, settled_fx,
    state_of,
};
use super::*;
use crate::audit::AuditAction;
use crate::ledger::lifecycle::Resumed;
use crate::ledger::settlement::Withdrawal;
use crate::lifecycle::keys::inbound_reference;
use crate::lifecycle::{Resolution, State as OpState};
use crate::operator::OperatorOpKind;
use crate::settlement::{DEPOSIT_CREDITS, EventKind, Incident};

/// A deposit of 40 to an account `status` left as it says, recorded and then found final, in a
/// book at rules version `generation`.
fn deposit_to(
    generation: u64,
    status: AccountStatus,
) -> (Fx, Caller, Caller, AccountId, OperationId) {
    let mut fx = settled_fx();
    fx.ledger.set_generation(generation, false);
    let (owner, acct) = funded_in(&mut fx, 0, Custody::Delegated);
    let ops = staff(
        &mut fx,
        &[
            OperatorOpKind::FreezeAccount,
            OperatorOpKind::UnfreezeAccount,
            OperatorOpKind::Resume,
            OperatorOpKind::ResolveOperation,
        ],
    );
    match status {
        AccountStatus::Active => {}
        AccountStatus::Frozen => {
            let ctx = fx.ctx(ops);
            fx.ledger.freeze_account(&ctx, acct, b"order 7").unwrap();
        }
        AccountStatus::Closing | AccountStatus::Closed => {
            let ctx = fx.ctx(owner);
            fx.ledger.close_account(&ctx, acct).unwrap();
        }
    }
    let r = record(0, EventKind::Deposited, None, Some(acct), 40);
    fx.ledger.record_observation(r, 5).unwrap();
    check(&mut fx, 0, true);
    (
        fx,
        owner,
        ops,
        acct,
        inbound_reference(&coordinate(0).bytes()),
    )
}

fn refusals(fx: &Fx) -> usize {
    let state = fx.ledger.state();
    let refused = |i: &Incident| matches!(i, Incident::SettlementRefused { .. });
    let kept = state.settlement().incidents().iter();
    let audited = state.audit().outbox();
    kept.filter(|i| refused(i)).count()
        + audited
            .filter(|r| matches!(&r.action, AuditAction::Incident(i) if refused(i)))
            .count()
}

/// The value entered the book once: `held` in `acct`, and the trial balance at zero.
fn credited(fx: &Fx, acct: &AccountId, held: i128) {
    assert_eq!(available(fx, acct), held);
    assert_eq!(fx.ledger.trial_balance(&usd()), Ok(0));
}

/// `INV-9`, `REQ-LA-7`: a deposit to a frozen account is credited, and what it credits is not
/// spent while the freeze lasts.
#[test]
fn inv_9_a_deposit_to_a_frozen_account_is_credited_and_not_spendable() {
    let (mut fx, owner, ops, acct, op) = deposit_to(DEPOSIT_CREDITS, AccountStatus::Frozen);
    assert_eq!(state_of(&fx, &op), OpState::Settled);
    assert_eq!(refusals(&fx), 0);
    credited(&fx, &acct, 40);
    let ctx = fx.ctx(owner);
    assert_eq!(
        fx.ledger
            .reserve(&ctx, acct, usd(), Minor::new(1))
            .map(|a| a.value),
        Err(Refusal::AccountFrozen)
    );
    let ctx = fx.ctx(ops);
    fx.ledger.unfreeze_account(&ctx, acct, b"order 8").unwrap();
    let ctx = fx.ctx(owner);
    fx.ledger
        .reserve(&ctx, acct, usd(), Minor::new(40))
        .unwrap();
}

/// A closed account takes no credit, at either rules version: the deposit stays `Final`, on
/// record.
#[test]
fn inv_9_a_deposit_to_a_closed_account_is_not_credited() {
    for generation in [DEPOSIT_CREDITS - 1, DEPOSIT_CREDITS] {
        let (fx, _, _, acct, op) = deposit_to(generation, AccountStatus::Closed);
        assert_eq!(state_of(&fx, &op), OpState::Final, "{generation}");
        assert_eq!(refusals(&fx), 1);
        credited(&fx, &acct, 0);
    }
}

/// `REQ-RT-16`: before [`DEPOSIT_CREDITS`] an input is decided as it was then; an open account is
/// credited at either.
#[test]
fn req_rt_16_before_its_version_a_deposit_is_decided_as_it_was() {
    let (fx, _, _, acct, op) = deposit_to(DEPOSIT_CREDITS - 1, AccountStatus::Frozen);
    assert_eq!(state_of(&fx, &op), OpState::Final);
    assert_eq!(refusals(&fx), 1);
    credited(&fx, &acct, 0);
    for generation in [DEPOSIT_CREDITS - 1, DEPOSIT_CREDITS] {
        let (fx, _, _, acct, op) = deposit_to(generation, AccountStatus::Active);
        assert_eq!(state_of(&fx, &op), OpState::Settled, "{generation}");
        credited(&fx, &acct, 40);
    }
}

/// `INV-9`, `INV-23`: a deposit left `Final` before [`DEPOSIT_CREDITS`] is credited by the
/// operator's `resume` from it on, the account still frozen, and once: the same command again,
/// another one, and the record checked again change nothing.
#[test]
fn inv_23_a_deposit_left_at_final_is_credited_once_by_resume() {
    let (mut fx, _, ops, acct, op) = deposit_to(DEPOSIT_CREDITS - 1, AccountStatus::Frozen);
    let ctx = at(fx.ctx(ops), 31);
    assert_eq!(
        fx.ledger.resume(&ctx, op, b"ticket 1"),
        Err(Refusal::AccountFrozen)
    );
    fx.ledger.set_generation(DEPOSIT_CREDITS, false);
    let ctx = at(fx.ctx(ops), 32);
    let moved = Ok(Resumed::Moved(OpState::Settled));
    assert_eq!(fx.ledger.resume(&ctx, op, b"ticket 1"), moved);
    credited(&fx, &acct, 40);
    let _ = fx.ledger.resume(&ctx, op, b"ticket 1");
    credited(&fx, &acct, 40);
    let ctx = at(fx.ctx(ops), 33);
    assert!(fx.ledger.resume(&ctx, op, b"ticket 2").is_err());
    credited(&fx, &acct, 40);
    check(&mut fx, 0, true);
    credited(&fx, &acct, 40);
    assert_eq!(state_of(&fx, &op), OpState::Settled);
}

/// `INV-9`, `REQ-RC-3`: past its deadline such a deposit is in `Needs-Review`, where `resume` moves
/// nothing. An operator resolves it citing its own record, and it is credited once.
#[test]
fn req_rc_3_a_deposit_past_its_deadline_is_credited_once_by_its_record() {
    let (mut fx, _, ops, acct, op) = deposit_to(DEPOSIT_CREDITS - 1, AccountStatus::Frozen);
    fx.ledger.tick(60).unwrap();
    assert_eq!(state_of(&fx, &op), OpState::NeedsReview);
    let settle = |fx: &mut Fx, now| {
        let ctx = at(fx.ctx(ops), now);
        fx.ledger
            .resolve_operation(&ctx, req(op, Resolution::Settle, cite(0)), b"ticket 3")
            .map(|a| a.value)
    };
    assert_eq!(settle(&mut fx, 61), Err(Refusal::AccountFrozen));
    fx.ledger.set_generation(DEPOSIT_CREDITS, false);
    let ctx = at(fx.ctx(ops), 62);
    assert_ne!(
        fx.ledger.resume(&ctx, op, b"ticket 3"),
        Ok(Resumed::Moved(OpState::Settled))
    );
    credited(&fx, &acct, 0);
    settle(&mut fx, 63).unwrap();
    assert_eq!(state_of(&fx, &op), OpState::Settled);
    credited(&fx, &acct, 40);
    assert!(settle(&mut fx, 64).is_err());
    credited(&fx, &acct, 40);
}

/// `INV-9`, `REQ-LA-7`, at either rules version: a withdrawal handed to the adapter ends when its
/// record is final, its payer frozen since. Its value leaves the reservation, and what did not
/// execute returns to the payer. An account whose whole balance is in an open withdrawal does not
/// close.
#[test]
fn inv_9_a_withdrawal_ends_with_its_payer_frozen_after_it() {
    for generation in [DEPOSIT_CREDITS - 1, DEPOSIT_CREDITS] {
        for executed in [30, 25] {
            let mut fx = settled_fx();
            fx.ledger.set_generation(generation, false);
            let (owner, acct) = funded_in(&mut fx, 30, Custody::Delegated);
            let ops = staff(&mut fx, &[OperatorOpKind::FreezeAccount]);
            let ctx = at(fx.ctx(owner), 10);
            let w = Withdrawal {
                payer: acct,
                asset: usd(),
                amount: Minor::new(30),
                deadline: Some(40),
            };
            fx.ledger.withdraw(&ctx, &w).unwrap();
            let instruction = fx.ledger.submit_outbound(&ctx, TO).unwrap().value;
            fx.ledger
                .acknowledge(ADAPTER, ctx.op, instruction.digest(), 11)
                .unwrap();
            let close = at(fx.ctx(owner), 12);
            assert!(matches!(
                fx.ledger.close_account(&close, acct),
                Err(Refusal::AccountNotEmpty)
            ));
            let freeze = at(fx.ctx(ops), 13);
            fx.ledger.freeze_account(&freeze, acct, b"order 7").unwrap();

            let r = record(0, EventKind::Withdrawn, Some(ctx.op), None, executed);
            fx.ledger.record_observation(r, 20).unwrap();
            check(&mut fx, 0, true);
            assert_eq!(state_of(&fx, &ctx.op), OpState::Settled, "{generation}");
            assert_eq!(refusals(&fx), 0);
            assert!(!fx.ledger.state().reservations().has_open(&acct));
            credited(&fx, &acct, 30 - i128::from(executed));
        }
    }
}
